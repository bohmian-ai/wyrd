//! `T1` phase planning and decoded-tile ingest tests, plus plan and ingest
//! helpers shared with sibling tile-ingest tests.

use super::*;
use crate::aggregate_exec::state::AggKind;
use crate::aggregate_exec::tile_ingest::{extract_f64_value, extract_numeric_slot_bits};
use crate::engine::t1::{MachineFacts, PARTITION_WIDE_MIN_BITS};
use crate::engine::{RecordDesc, SlotKind};

/// `T1Plan::plan_phase` grants at least 2 MiB of worker storage for 32-, 48-,
/// and 64-byte records at widths 2, 8, and 16, pins every plan to the common
/// partition bits, and opens a `T1` with at least 64 records per block and
/// 1,024 slots.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn plan_phase_exercises_32_48_64_byte_records_and_reduces_flushes() {
    for rec_words in [4_usize, 6, 8] {
        let slots = vec![SlotKind::Count; rec_words - 1];
        let desc = RecordDesc::try_new(1, 1, &slots, Some(0), false).expect("desc");
        assert_eq!(desc.bytes(), rec_words * 8);
        for width in [2_u16, 8, 16] {
            let p = T1Plan::plan_phase(
                &desc,
                5_000_000,
                1_250_000,
                width,
                1 << 30,
                MachineFacts::reference(),
            )
            .expect("plan_phase");
            assert!(p.worker_storage_bytes >= (2 << 20));
            assert_eq!(p.t1_plan.width, width);
            assert_eq!(p.t1_plan.pinned_partition_bits, Some(p.common_pbits));
            let mut buf = vec![0_u64; p.worker_storage_bytes / 8];
            let t1 = T1::try_open(&mut buf, &desc, p.t1_plan).expect("open");
            assert!(t1.geometry().block_recs >= 64);
            assert!(t1.geometry().cap >= 1024);
        }
    }
}

/// Without row or group statistics `plan_phase` still plans at least the
/// wide-partition minimum bits with identical geometry for every worker and
/// absorbs 5,000 pushes in at most one flush, while a grant too small for one
/// block is refused.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn plan_phase_handles_missing_stats_and_tight_grants_safely() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let missing = T1Plan::plan_phase(&desc, 0, 0, 16, 1 << 30, MachineFacts::reference())
        .expect("missing stats");
    assert!(missing.common_pbits >= PARTITION_WIDE_MIN_BITS);
    let mut buf = vec![0_u64; missing.worker_storage_bytes / 8];
    let mut t1_a = T1::try_open(&mut buf, &desc, missing.t1_plan).expect("open a");
    let mut buf_b = vec![0_u64; missing.worker_storage_bytes / 8];
    let t1_b = T1::try_open(&mut buf_b, &desc, missing.t1_plan).expect("open b");
    assert_eq!(t1_a.geometry().parts, t1_b.geometry().parts);

    let mut sink = crate::engine::block_store::BlockStore::new(
        t1_a.geometry().parts,
        desc.words(),
        TrackedReservation::new(
            "test_sink",
            &(Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                16 << 20,
            )) as Arc<dyn MemoryPool>),
        ),
    )
    .expect("sink");
    for i in 0..5_000_u64 {
        t1_a.push(&[i, 1], &mut sink).expect("push");
    }
    assert!(t1_a.flushes() <= 1);
    assert!(T1Plan::plan_phase(&desc, 1_000, 100, 4, 8 << 10, MachineFacts::reference()).is_err());
}

/// Verifies run-end decodes are cached per worker and run-end and constant
/// tiles extract the same slot bits and `f64` values as Arrow.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn run_end_and_constant_span_cols_cache_and_match_arrow_extraction() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut cache = WorkerRunEndCache::new(&pool);
    let ends = PrimitiveArray::from_iter([3_u64, 6, 10]).into_array();
    let vals = PrimitiveArray::from_iter([100_i32, -50, 200]).into_array();
    let ree = RunEnd::try_new(ends, vals, &mut ctx)
        .expect("r")
        .into_array();
    let view = ree.as_opt::<RunEnd>().expect("view");
    let (e1, v1, m1, h1) = cache.get_or_decode(&view, &mut ctx).expect("d1");
    assert!(!h1 && cache.get_or_decode(&view, &mut ctx).expect("d2").3);
    let (mut buf, anc) = (DenseTileBuf::default(), [true; 4]);
    decode_run_end_tile((&e1, &v1, &m1, 2), 0..4, &anc, &mut buf).expect("tile");
    let tile = TileCol::RunEnd {
        bits: &buf.bits.as_deref().expect("RunEnd bits")[..4],
        valid: &buf.valid[..4],
        ptype: PType::I32,
    };
    assert_eq!(
        extract_numeric_slot_bits(&tile, 0, &DataType::Int32, &DataType::Int64).expect("0"),
        Some(100)
    );
    assert_eq!(
        extract_numeric_slot_bits(&tile, 2, &DataType::Int32, &DataType::Int64).expect("2"),
        Some((-50_i64).cast_unsigned())
    );
    assert_eq!(
        extract_f64_value(&tile, 1, &DataType::Int32).expect("f"),
        Some(-50.0)
    );
    let c_scalar = Scalar::from(42_i64);
    let c_tile = TileCol::Constant {
        scalar: &c_scalar,
        ancestor_valid: &anc,
    };
    assert_eq!(
        extract_numeric_slot_bits(&c_tile, 2, &DataType::Int64, &DataType::Int64).expect("c"),
        Some(42)
    );
}

/// Row estimates use the access plan's row range, not the file's exact row statistics.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn estimate_rows_respects_vortex_access_plan_bounds() {
    let mut f = datafusion::datasource::listing::PartitionedFile::new("bounded.vortex", 1024);
    f.statistics = Some(Arc::new(datafusion::common::Statistics {
        num_rows: datafusion::common::stats::Precision::Exact(1_000_000),
        ..Default::default()
    }));
    f.extensions
        .insert(VortexAccessPlan::default().with_row_range(25..125));
    let fields = [("v", DataType::Int64, false)];
    let spec = test_agg_spec(&fields, vec![f], KeyLayout::Empty, (vec![], 1));
    assert_eq!(estimate_rows(&spec), 100);
}

/// Final spec over in-memory `files` of `(name, type, nullable)` `fields`, keyed by `layout`,
/// that averages every field after the first as nullable `Int64`, then counts rows.
///
/// # Panics
/// Panics if the in-memory store URL fails to parse.
fn test_agg_spec(
    fields: &[(&str, DataType, bool)],
    files: Vec<datafusion::datasource::listing::PartitionedFile>,
    layout: KeyLayout,
    (needed_scan_cols, output_partitions): (Vec<usize>, usize),
) -> VortexAggregateSpec {
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use vortex_datafusion::VortexSource;
    let field = |(n, dt, null): &(&str, DataType, bool)| Field::new(*n, dt.clone(), *null);
    let schema = Arc::new(Schema::new(fields.iter().map(field).collect::<Vec<_>>()));
    let session = crate::vortex_scan::oracle_vortex_session();
    let source = Arc::new(VortexSource::new(Arc::clone(&schema).into(), session));
    let url = datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://t");
    let cfg = FileScanConfigBuilder::new(url.expect("url"), Arc::clone(&source) as _)
        .with_file_groups(vec![FileGroup::new(files)])
        .build();
    let aggs = (1..schema.fields().len()).map(|proj_col| AggKind::Avg {
        proj_col,
        input_type: DataType::Int64,
        input_nullable: true,
    });
    let aggs: Vec<_> = aggs.chain([AggKind::CountStar]).collect();
    VortexAggregateSpec {
        file_scan_config: cfg,
        vortex_source: source,
        needed_scan_cols,
        computed_cols: vec![],
        layout,
        aggs,
        output_mode: crate::aggregate_exec::state::AggregateOutputMode::Final,
        having: vec![],
        top_k: None,
        output_partitions,
        output_schema: schema,
    }
}

/// Fixed-plus-string plan over a nullable `Int64` key and a Utf8 key with `COUNT(*)`, then
/// `SUM`, `AVG`, `MIN`, and `MAX` riders over an `Int64` value (proj col 2).
///
/// # Panics
/// Panics if the six-slot record layout is invalid.
fn build_register_tile_test_plan() -> (EngineAggPlan, Vec<AggKind>) {
    let slots = [
        SlotKind::Count,
        SlotKind::SumI64,
        SlotKind::AvgF64,
        SlotKind::MinI64,
        SlotKind::MaxI64,
        SlotKind::MinCode,
    ];
    let plan = EngineAggPlan {
        packed_str_null_bit: None,
        str_rep_slot_idx: Some(5),
        composite_rep_slots: Vec::new(),
        agg_slot_indices: vec![0, 1, 2, 3, 4],
        record: RecordDesc::try_new(5, 5, &slots, Some(0), true).expect("desc"),
        ..dict_count_plan(&[(0, DataType::Int64, true)])
    };
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 2,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Min {
            proj_col: 2,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Max {
            proj_col: 2,
            data_type: DataType::Int64,
            input_nullable: true,
        },
    ];
    (plan, aggs)
}

/// `[COUNT(*)]` plan keyed by `fixed` plus a Utf8 key projected after them,
/// laid out as `EngineAggPlan::try_compile` lays out that shape.
///
/// # Panics
///
/// Panics if `fixed` is not a valid fixed-key schema within 128 bits.
pub(in super::super) fn dict_count_plan(fixed: &[(usize, DataType, bool)]) -> EngineAggPlan {
    use crate::aggregate_exec::key_layout::FixedPlusStrOutputSlot as Slot;
    use crate::aggregate_exec::key_layout::{FixedKeySchema, FixedPlusStrSchema, StrKeySchema};
    let fixed_schema = FixedKeySchema::try_new(fixed, 128, false).expect("fixed");
    let str_col = StrKeySchema {
        proj_col: fixed.len(),
        data_type: DataType::Utf8,
        nullable: true,
    };
    let output_order = (0..fixed.len()).map(Slot::Fixed).chain([Slot::Str]);
    let layout = KeyLayout::FixedPlusStr(FixedPlusStrSchema {
        fixed_schema,
        str_col,
        output_order: output_order.collect(),
    });
    let spec = VortexAggregateSpec {
        aggs: vec![AggKind::CountStar],
        ..test_agg_spec(&[], vec![], layout, (vec![], 1))
    };
    EngineAggPlan::try_compile(&spec).expect("compile dict_count_plan")
}

/// `COUNT(*)` plus a string representative packs string nullability into bit
/// `63` of the last fixed word when room exists (`5` words narrow, `6` wide),
/// keeps explicit nullability for exact `64`/`128`-bit keys, and keeps validity
/// when `SUM`, `AVG`, `MIN`, or `MAX` riders are present.
///
/// # Panics
/// Panics if a plan fails to compile or an assertion does not hold.
#[test]
fn count_rep_plans_compile_compact_and_riders_keep_validity() {
    let spec = |fixed: &[(usize, DataType, bool)], aggs: Vec<AggKind>| VortexAggregateSpec {
        aggs,
        ..test_agg_spec(&[], vec![], dict_count_plan(fixed).layout, (vec![], 1))
    };
    let compile = |spec| EngineAggPlan::try_compile(&spec).expect("compile").record;
    let wide = [(0, DataType::Int64, false), (1, DataType::Int16, false)];
    let narrow_exact = [(0, DataType::Int64, false)];
    let wide_exact = [(0, DataType::Int64, false), (1, DataType::Int64, false)];
    for (fixed, key_words, words) in [
        (&wide[..], 4, 6),
        (&narrow_exact[..], 4, 6),
        (&wide_exact[..], 5, 7),
        (&[(0, DataType::Int16, false)], 3, 5),
        (&[(0, DataType::Int32, true)], 3, 5),
        (&[(0, DataType::Int64, true)], 4, 6),
    ] {
        let record = compile(spec(fixed, vec![AggKind::CountStar]));
        assert_eq!(
            (record.key_words, record.words(), record.validity),
            (key_words, words, None)
        );
        assert_eq!(
            record,
            dict_count_plan(fixed).record,
            "fixture matches the compiler"
        );
    }
    let (proj_col, data_type, i64t) = (0, DataType::Int64, DataType::Int64);
    let riders = [
        AggKind::Sum {
            proj_col,
            input_type: i64t.clone(),
            output_type: i64t.clone(),
            input_nullable: true,
        },
        AggKind::Avg {
            proj_col,
            input_type: i64t,
            input_nullable: true,
        },
        AggKind::Min {
            proj_col,
            data_type: data_type.clone(),
            input_nullable: true,
        },
        AggKind::Max {
            proj_col,
            data_type,
            input_nullable: true,
        },
    ];
    for rider in riders {
        let record = compile(spec(&narrow_exact, vec![AggKind::CountStar, rider]));
        assert!(record.validity.is_some(), "{:?}", record.slots);
    }
}

/// Opens the five-row nullable id, dictionary (`""`, `"a"`, NULL), and value lanes of the
/// register tile test.
///
/// # Panics
/// Panics if any lane fails to open.
fn open_register_tile_sources(
    plan: &EngineAggPlan,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
    ctx: &mut ExecutionCtx,
) -> (
    crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
    crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
    PreparedDictLane,
    TextPart,
) {
    use crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny;
    use vortex::array::arrays::{DictArray, VarBinViewArray};
    let ids =
        PrimitiveArray::from_option_iter([Some(7_i64), Some(7), None, None, Some(9)]).into_array();
    let dict_vals = VarBinViewArray::from_iter_nullable_str([Some(""), Some("a")]).into_array();
    let dict_codes =
        PrimitiveArray::from_option_iter([Some(0_u32), Some(0), Some(1), Some(1), None])
            .into_array();
    let dict = DictArray::try_new(dict_codes, dict_vals)
        .expect("dict")
        .into_array();
    let vals = PrimitiveArray::from_option_iter([Some(10_i64), Some(20), Some(5), None, Some(-3)])
        .into_array();
    let p_id = PreparedPrimitiveAny::try_open(ids, &[], ctx)
        .expect("i")
        .expect("p");
    let p_val = PreparedPrimitiveAny::try_open(vals, &[], ctx)
        .expect("v")
        .expect("p");
    let (dict_lane, text_part, _) =
        open_prepared_dict_lane_and_part(&dict, &[], plan.fp_keys, pool, cancel, ctx)
            .expect("d")
            .expect("lane");
    (p_id, p_val, dict_lane, text_part)
}

/// Per-partition drained records `(part_id, records)` in delivery order.
pub(in super::super) type PartitionedRecords = Vec<(u32, Vec<Vec<u64>>)>;

/// Output of [`ingest_tiles_partitioned`]: per-partition pushed records in
/// delivery order, closed-run count, per-tile open carry snapshots,
/// `T1::direct_slot_bypass_calls()`, and `T1::fixed_push_calls()`.
pub(in super::super) struct PartitionedIngestResult {
    /// `(part_id, records)` for every partition `0..parts`.
    pub(in super::super) parts: PartitionedRecords,
    /// Closed-run `T1` emissions recorded in `bufs.hashes`.
    pub(in super::super) hashes: usize,
    /// Open carry snapshot recorded after each tile.
    pub(in super::super) carries: Vec<Vec<u64>>,
    /// Successful bypass `T1Writer::emit_fixed` calls observed on `T1`.
    pub(in super::super) direct_slot_bypass_calls: usize,
    /// Successful `T1Writer::push_fixed` calls observed on `T1`.
    pub(in super::super) fixed_push_calls: usize,
}

/// Drains every partition `0..parts` of `store` into `(part, records)` pairs
/// preserving delivery order and returning `(parts_vec, total_records)`.
///
/// # Panics
/// Panics if visiting any partition fails.
fn drain_store_by_partition(
    store: &crate::engine::block_store::BlockStore,
    parts_count: usize,
    record_words: usize,
) -> (PartitionedRecords, usize) {
    use crate::engine::owner::PartitionInput as _;
    let mut parts = Vec::with_capacity(parts_count);
    let mut total_recs = 0_usize;
    for part in 0..u32::try_from(parts_count).expect("p") {
        let mut part_recs = Vec::new();
        store
            .visit_partition(part, &mut |span| {
                part_recs.extend(span.chunks_exact(record_words).map(<[u64]>::to_vec));
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .expect("visit");
        total_recs += part_recs.len();
        parts.push((part, part_recs));
    }
    (parts, total_recs)
}

/// Pushes `tiles` (`(columns, rows)`) through one dirty-started carry and
/// poison-initialized `T1` slab, forcing `short_runs` before each tile when
/// `force_rows` is set, and returns the exact partition-by-partition drained
/// records (preserving partition IDs and order), closed-run counts, carry
/// snapshots, and direct-slot / fixed-push counters. Asserts `pool.reserved() == 0`
/// after dropping the local store and ingest buffers.
///
/// # Panics
/// Panics if phase planning, `T1` or store setup, any tile push, the
/// carry flush, the drain, or memory settlement fails.
pub(in super::super) fn ingest_tiles_partitioned(
    (plan, aggs): (&EngineAggPlan, &[AggKind]),
    tiles: &[(Vec<TileCol<'_>>, usize)],
    (force_rows, bypass): (Option<bool>, bool),
    pool: &Arc<dyn MemoryPool>,
) -> PartitionedIngestResult {
    use vortex::array::VortexSessionExecute as _;
    let reserved_before = pool.reserved();
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let rows = tiles.iter().map(|t| t.1 as u64).sum::<u64>().max(1);
    let facts = MachineFacts::reference();
    let mut phase = T1Plan::plan_phase(&plan.record, rows, rows, 1, 1 << 26, facts).expect("phase");
    phase.t1_plan.policy.declared_bypass = bypass;
    let mut t1_storage = vec![0xA5A5_5A5A_DEAD_BEEF_u64; phase.worker_storage_bytes / 8];
    let mut t1 = T1::try_open(&mut t1_storage, &plan.record, phase.t1_plan).expect("t1");
    assert_eq!(t1.is_bypass(), bypass, "declared bypass opens T1 in bypass");
    let parts_count = 1_usize << phase.common_pbits;
    let mut store = crate::engine::block_store::BlockStore::new(
        parts_count,
        plan.record.words(),
        TrackedReservation::new("test_store", pool),
    )
    .expect("store");
    let mut bufs = TileIngestBuffers {
        dict_cache: DictValuesCache::new(pool),
        text_reg: WorkerTextRegistry::new(0),
        text_res: FusedReservation::new("test_text", pool),
        carry_rec: vec![u64::MAX; plan.record.words()],
        carry_key: CarryKey::default(),
        carry_open: false,
        scratch_fixed: Vec::new(),
        scratch_valid: Vec::new(),
        agg_ops: Vec::new(),
        hashes: 0,
        fallback_rows: 0,
        short_runs: false,
        composite: CompositeScratch::default(),
    };
    let mut carries = Vec::new();
    for (cols, len) in tiles {
        bufs.short_runs = force_rows.unwrap_or(bufs.short_runs);
        let sink = TileSink {
            t1: t1.writer(None),
            store: &mut store,
        };
        push_decoded_tile_fast(plan, aggs, cols, *len, &mut bufs, &mut ctx, sink).expect("push");
        carries.extend(bufs.carry_open.then(|| bufs.carry_rec.clone()));
    }
    let hashes = bufs.hashes;
    let (direct_slot_bypass_calls, fixed_push_calls) =
        (t1.direct_slot_bypass_calls(), t1.fixed_push_calls());
    if bypass {
        assert_eq!(t1.appender_opens(), tiles.len());
        assert_eq!(t1.appender_records(), hashes as u64);
    }
    if bufs.carry_open {
        t1.push(&bufs.carry_rec, &mut store).expect("flush carry");
    }
    let flushed = hashes + usize::from(bufs.carry_open);
    if bypass {
        assert_eq!(
            t1.appender_opens(),
            tiles.len() + usize::from(bufs.carry_open)
        );
        assert_eq!(t1.appender_records(), flushed as u64);
    }
    let cancel_reg = crate::engine::t1::T1CancelRegistration::new(CancellationToken::new());
    t1.flush_and_drain_with_cancel(&mut store, Some(cancel_reg.flag()))
        .expect("drain");
    let (parts, total_recs) = drain_store_by_partition(&store, parts_count, plan.record.words());
    assert!(
        !bypass || total_recs == flushed,
        "bypass keeps every pushed record"
    );
    drop((store, bufs));
    assert_eq!(pool.reserved(), reserved_before, "tracked memory leaked");
    PartitionedIngestResult {
        parts,
        hashes,
        carries,
        direct_slot_bypass_calls,
        fixed_push_calls,
    }
}

/// Pushes `tiles` (`(columns, rows)`) through [`ingest_tiles_partitioned`] and
/// flattens the drained records (sorted when `!bypass`).
///
/// # Panics
/// Panics as [`ingest_tiles_partitioned`] does.
pub(in super::super) fn ingest_tiles_sorted(
    (plan, aggs): (&EngineAggPlan, &[AggKind]),
    tiles: &[(Vec<TileCol<'_>>, usize)],
    (force_rows, bypass): (Option<bool>, bool),
    pool: &Arc<dyn MemoryPool>,
) -> (Vec<Vec<u64>>, usize, Vec<Vec<u64>>) {
    let out = ingest_tiles_partitioned((plan, aggs), tiles, (force_rows, bypass), pool);
    let mut recs: Vec<Vec<u64>> = out.parts.into_iter().flat_map(|(_, r)| r).collect();
    if !bypass {
        recs.sort_unstable();
    }
    (recs, out.hashes, out.carries)
}

/// One dictionary count tile of the kernel parity tests.
#[derive(Clone)]
pub(in super::super) struct DictTile {
    /// Fixed-key column arrays.
    pub(in super::super) fixed: Vec<ArrayRef>,
    /// Dictionary values the codes index.
    pub(in super::super) dict: Vec<&'static str>,
    /// Per-row dictionary codes; `None` is a NULL string.
    pub(in super::super) codes: Vec<Option<u32>>,
}

/// Runs `tiles` (tile `i` is part `i % 2`; an empty tile follows the first) through the
/// `[COUNT(*)]` kernel with `short_runs` off, on, and adaptive, and through the general row
/// path folding `COUNT` of an all-valid constant into the same layout, all through bypass
/// `T1`. Asserts each kernel run emits the general path's closed records word for word in
/// push order, the same `T1` push count, and the same carry record after every tile, and
/// returns their per-key `(count, minimum representative)` fold and closed-run `T1` pushes.
///
/// # Panics
/// Panics if lane setup or ingest fails, or any kernel run diverges from the general path.
pub(in super::super) fn dict_count_differential(
    plan: &EngineAggPlan,
    tiles: &[DictTile],
) -> (std::collections::BTreeMap<Vec<u64>, (u64, u64)>, usize) {
    use crate::engine::MINCODE_NONE;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, VarBinViewArray};
    let session = crate::vortex_scan::oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let cancel = CancellationToken::new();
    let mut lane = |t: &DictTile| {
        let codes = PrimitiveArray::from_option_iter(t.codes.iter().copied()).into_array();
        let values = VarBinViewArray::from_iter_str(t.dict.iter().copied()).into_array();
        let dict = DictArray::try_new(codes, values).expect("dict");
        let (fp, dict) = (plan.fp_keys, dict.into_array());
        open_prepared_dict_lane_and_part(&dict, &[], fp, &pool, &cancel, &mut ctx)
            .expect("open")
            .expect("lane")
            .0
    };
    let lanes: Vec<_> = tiles.iter().map(&mut lane).collect();
    let (one, ancestor_valid) = (Scalar::from(1_i64), [true; TILE_ROWS]);
    let mut storages = Vec::new();
    storages.resize_with(tiles.len(), PreparedLaneStorage::new_unpooled);
    let mut int_bufs: Vec<Vec<_>> = (tiles.iter())
        .map(|t| t.fixed.iter().map(|_| None).collect())
        .collect();
    let (mut cols, slots) = (Vec::new(), storages.iter_mut().zip(&mut int_bufs));
    for (i, (t, (s, fb))) in tiles.iter().zip(slots).enumerate() {
        let n = t.codes.len();
        let mut tile: Vec<_> = (t.fixed.iter().zip(fb.iter_mut()))
            .map(|(a, b)| bind_arrow_int_tile(a.as_ref(), 0..n, &ancestor_valid[..n], b))
            .map(|bound| TileCol::Primitive(bound.expect("int")))
            .collect();
        let (lane, part_id) = (&lanes[i], u32::try_from(i % 2).expect("part"));
        let codes = lane.decode_codes_tile(0..n, s).expect("codes");
        tile.push(TileCol::Dict {
            tile: codes,
            lane,
            part_id,
            extrema_part_id: None,
        });
        tile.push(TileCol::Constant {
            scalar: &one,
            ancestor_valid: &ancestor_valid,
        });
        cols.push((tile, n));
    }
    cols.insert(1, (cols[0].0.clone(), 0));
    let proj_col = plan.str_proj_col.expect("str") + 1;
    let general = [AggKind::Count {
        proj_col,
        input_type: DataType::Int64,
    }];
    let general_run = ingest_tiles_partitioned((plan, &general), &cols, (None, true), &pool);
    assert_eq!(
        general_run.direct_slot_bypass_calls, 0,
        "general path must not use direct-slot emit_fixed"
    );
    // The kernel always collapses runs, whatever the string-free `short_runs` flag says.
    for f in [Some(false), Some(true), None] {
        let kernel =
            ingest_tiles_partitioned((plan, &[AggKind::CountStar]), &cols, (f, true), &pool);
        assert_eq!(
            kernel.parts, general_run.parts,
            "partition parity force_rows={f:?}"
        );
        assert_eq!(kernel.hashes, general_run.hashes, "hashes force_rows={f:?}");
        assert_eq!(
            kernel.carries, general_run.carries,
            "carries force_rows={f:?}"
        );
        assert_eq!(
            kernel.direct_slot_bypass_calls, kernel.hashes,
            "every closed kernel bypass run must use direct-slot emission (force_rows={f:?})"
        );
        assert_eq!(
            kernel.fixed_push_calls, 0,
            "migrated kernel must not route closed runs through push_fixed (force_rows={f:?})"
        );
    }
    let (d, mut groups) = (&plan.record, std::collections::BTreeMap::new());
    let (count, rep) = (d.slots[0].offset, d.slots[1].offset);
    for rec in general_run.parts.into_iter().flat_map(|(_, r)| r) {
        let key = rec[..d.key_words].to_vec();
        let e = groups.entry(key).or_insert((0, MINCODE_NONE));
        *e = (e.0 + rec[count], e.1.min(rec[rep]));
    }
    (groups, general_run.hashes)
}

/// Register tile ingest must collapse equal dictionary codes, NULL and empty
/// strings into distinct valid groups and release all reserved memory.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn register_ingest_tile_collapses_dict_nulls_empty_and_riders() {
    use crate::engine::record_valid;
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;
    let vx_session = crate::vortex_scan::oracle_vortex_session();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (plan, aggs) = build_register_tile_test_plan();
    let cancel = CancellationToken::new();
    let (p_id, p_val, dict_lane, _text_part) =
        open_register_tile_sources(&plan, &pool, &cancel, &mut ctx);
    let mut st = [(); 3].map(|()| PreparedLaneStorage::new_unpooled());
    let [s0, s1, s2] = &mut st;
    let tile_cols = vec![
        TileCol::Primitive(p_id.decode_tile(0..5, s0).expect("t0")),
        TileCol::Dict {
            tile: dict_lane.decode_codes_tile(0..5, s1).expect("t1"),
            lane: &dict_lane,
            part_id: 0,
            extrema_part_id: None,
        },
        TileCol::Primitive(p_val.decode_tile(0..5, s2).expect("t2")),
    ];
    let (recs, ..) = ingest_tiles_sorted((&plan, &aggs), &[(tile_cols, 5)], (None, false), &pool);
    assert_eq!(recs.len(), 3);
    assert!(recs.iter().all(|rec| record_valid(&plan.record, rec, 0)));
    drop((st, dict_lane));
    assert_eq!(pool.reserved(), 0);
}

/// Builds a `FixedU64` plan over an `Int64` key (proj col 0) with
/// `COUNT(*)`, `COUNT`, `SUM` and `AVG` over an `Int64` value (proj col 1)
/// and a `Float64` `SUM` (proj col 2) that takes the generic prepared op.
///
/// # Panics
///
/// Panics if the fixed key schema or record descriptor is rejected.
pub(in super::super) fn build_numeric_tile_test_plan() -> (EngineAggPlan, Vec<AggKind>) {
    use crate::aggregate_exec::key_layout::FixedKeySchema;
    use crate::storage::dictionary::key::FingerprintKeys;
    let schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false).expect("fixed");
    let slots = [
        SlotKind::Count,
        SlotKind::Count,
        SlotKind::SumI64,
        SlotKind::AvgF64,
        SlotKind::SumF64,
    ];
    let plan = EngineAggPlan {
        layout: KeyLayout::FixedU64(schema),
        fp_keys: FingerprintKeys::process(),
        fixed_words: 1,
        packed_str_null_bit: None,
        str_proj_col: None,
        str_rep_slot_idx: None,
        composite_rep_slots: Vec::new(),
        agg_slot_indices: vec![0, 1, 2, 3, 4],
        record: RecordDesc::try_new(1, 1, &slots, Some(0), true).expect("desc"),
    };
    let sum = |proj_col, dt: DataType| AggKind::Sum {
        proj_col,
        input_type: dt.clone(),
        output_type: dt,
        input_nullable: true,
    };
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Count {
            proj_col: 1,
            input_type: DataType::Int64,
        },
        sum(1, DataType::Int64),
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int64,
            input_nullable: true,
        },
        sum(2, DataType::Float64),
    ];
    (plan, aggs)
}

/// Typed Arrow tile folds must match the generic path across key shapes, tile
/// boundaries, ingest modes, NULLs, and wrapping `SUM` overflow.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn typed_tile_folds_match_generic_across_key_shapes_tiles_and_overflow() {
    use arrow::array::{Float64Array, Int64Array};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (plan, aggs) = build_numeric_tile_test_plan();
    let n = 2500_i64;
    let vals: Vec<Option<i64>> = (0..n)
        .map(|r| (r % 7 != 0).then_some(if r % 11 == 0 { i64::MAX - r } else { r - 1000 }))
        .collect();
    let v_arrow = Int64Array::from(vals.clone());
    let f_arrow = Float64Array::from_iter((0..n).map(|r| (r % 5 != 0).then_some(r as f64)));
    let all_valid = vec![true; 1024];
    let ranges = [0..1024_usize, 1024..1500, 1500..2500];
    let key_fns: [fn(i64) -> i64; 4] = [|_| 3, |r| r / 300, |r| (r * 7919) % 1009, |r| r % 2];
    for key_of in key_fns {
        let k_arrow = Int64Array::from_iter_values((0..n).map(key_of));
        let run = |typed: bool, force: Option<bool>| {
            let mut bufs: Vec<Option<DenseTileBuf>> = (0..6).map(|_| None).collect();
            let mut tiles: Vec<_> = ranges
                .iter()
                .zip(bufs.as_chunks_mut::<2>().0)
                .map(|(rows, [kb, vb])| {
                    let anc = &all_valid[..rows.len()];
                    let bind = |arr, buf| {
                        TileCol::Primitive(
                            bind_arrow_int_tile(arr, rows.clone(), anc, buf).expect("int"),
                        )
                    };
                    let generic = |arr| TileCol::Arrow {
                        arr,
                        offset: rows.start,
                        ancestor_valid: anc,
                    };
                    let v = if typed {
                        bind(&v_arrow, vb)
                    } else {
                        generic(&v_arrow)
                    };
                    (vec![bind(&k_arrow, kb), v, generic(&f_arrow)], rows.len())
                })
                .collect();
            tiles.push((Vec::new(), 0));
            ingest_tiles_sorted((&plan, &aggs), &tiles, (force, false), &pool).0
        };
        // Adaptive, forced per-row, and forced run-collapse modes.
        for force in [None, Some(true), Some(false)] {
            assert_eq!(run(true, force), run(false, force));
        }
        let typed = run(true, None);
        let total = |slot: usize| {
            let off = plan.record.slots[slot].offset;
            typed
                .iter()
                .fold(0_u64, |acc, rec| acc.wrapping_add(rec[off]))
        };
        assert_eq!(total(0), 2500);
        assert_eq!(total(1), vals.iter().flatten().count() as u64);
        let sum = vals
            .iter()
            .flatten()
            .fold(0_i64, |acc, v| acc.wrapping_add(*v));
        assert_eq!(total(2), sum.cast_unsigned());
    }
}

/// Arrow `Int32` byte-length tiles must bind zero-copy with combined Arrow and
/// ancestor validity, reject non-integer arrays, and fold `AVG` exactly.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn arrow_byte_length_tile_binds_typed_and_folds_avg() {
    use crate::engine::record_valid;
    use arrow::array::{Float64Array, Int32Array, Int64Array};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    // Byte lengths of "", "ascii", a 3-char CJK string, one emoji, a NULL
    // URL, and a row whose ancestor struct is NULL.
    let lens = Int32Array::from(vec![Some(0), Some(5), Some(9), Some(4), None, Some(7)]);
    let anc = [true, true, true, true, true, false];
    let (mut buf, mut all_buf) = (None, None);
    let bound = bind_arrow_int_tile(&lens, 0..6, &anc, &mut buf).expect("typed");
    let PreparedPrimitiveTile::I32(t) = bound else {
        panic!("i32 tile")
    };
    assert!(std::ptr::eq(t.values.as_ptr(), lens.values().as_ptr()));
    let mask = [true, true, true, true, false, false];
    assert_eq!(t.validity, TileValidity::Mask(&mask));
    let all = bind_arrow_int_tile(&lens, 0..4, &anc[..4], &mut all_buf).expect("typed");
    assert!(matches!(all, PreparedPrimitiveTile::I32(t) if t.validity == TileValidity::AllValid));
    assert!(all_buf.is_none());
    let floats = Float64Array::from(vec![1.0; 6]);
    assert!(bind_arrow_int_tile(&floats, 0..6, &anc, &mut None).is_none());
    let (plan, aggs) = build_numeric_tile_test_plan();
    let keys = Int64Array::from(vec![1_i64; 6]);
    let (mut kb, mut vb) = (None, None);
    let k = bind_arrow_int_tile(&keys, 0..6, &[true; 6], &mut kb).expect("k");
    let v = bind_arrow_int_tile(&lens, 0..6, &anc, &mut vb).expect("v");
    let f = TileCol::Arrow {
        arr: &floats,
        offset: 0,
        ancestor_valid: &anc,
    };
    let cols = vec![TileCol::Primitive(k), TileCol::Primitive(v), f];
    let (recs, ..) = ingest_tiles_sorted((&plan, &aggs), &[(cols, 6)], (None, false), &pool);
    let [rec] = recs.as_slice() else {
        panic!("one group")
    };
    let slot = |i: usize| plan.record.slots[i].offset;
    assert_eq!((rec[slot(0)], rec[slot(1)], rec[slot(2)]), (6, 4, 18));
    assert_eq!((f64::from_bits(rec[slot(3)]), rec[slot(3) + 1]), (18.0, 4));
    assert!(record_valid(&plan.record, rec, 3));
}

/// Equal dictionary codes from different parts must group by their string
/// value, not their code, across a carry spanning both parts.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn equal_dict_codes_in_different_parts_resolve_by_string() {
    use crate::engine::record_valid;
    use arrow::array::Int64Array;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, VarBinViewArray};
    let vx_session = crate::vortex_scan::oracle_vortex_session();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (plan, aggs) = build_register_tile_test_plan();
    let cancel = CancellationToken::new();
    let mut lane = |strs: [&str; 2], codes: [u32; 3]| {
        let vals = VarBinViewArray::from_iter_str(strs).into_array();
        let codes = PrimitiveArray::from_iter(codes).into_array();
        let dict = DictArray::try_new(codes, vals).expect("dict").into_array();
        open_prepared_dict_lane_and_part(&dict, &[], plan.fp_keys, &pool, &cancel, &mut ctx)
            .expect("d")
            .expect("lane")
            .0
    };
    // Part 0 ends on code 0 = "x"; part 1 starts on code 0 = "y".
    let lane_a = lane(["x", "y"], [1, 1, 0]);
    let lane_b = lane(["y", "x"], [0, 0, 1]);
    let (ids, vals) = (
        Int64Array::from(vec![7_i64; 3]),
        Int64Array::from(vec![1_i64, 2, 3]),
    );
    let mut st: Vec<_> = (0..2)
        .map(|_| PreparedLaneStorage::new_unpooled())
        .collect();
    let mut bufs: Vec<Option<DenseTileBuf>> = (0..4).map(|_| None).collect();
    let tiles: Vec<_> = [(&lane_a, 0_u32), (&lane_b, 1)]
        .into_iter()
        .zip(st.iter_mut().zip(bufs.as_chunks_mut::<2>().0))
        .map(|((lane, part_id), (s, [ib, vb]))| {
            let bind = |arr, buf| {
                TileCol::Primitive(bind_arrow_int_tile(arr, 0..3, &[true; 3], buf).expect("i"))
            };
            let tile = lane.decode_codes_tile(0..3, s).expect("codes");
            let dict = TileCol::Dict {
                tile,
                lane,
                part_id,
                extrema_part_id: None,
            };
            (vec![bind(&ids, ib), dict, bind(&vals, vb)], 3)
        })
        .collect();
    let (recs, ..) = ingest_tiles_sorted((&plan, &aggs), &tiles, (None, false), &pool);
    let slot = |i: usize| plan.record.slots[i].offset;
    let mut groups: Vec<_> = recs
        .iter()
        .map(|rec| (rec[slot(0)], rec[slot(1)]))
        .collect();
    groups.sort_unstable();
    // "x": row 2 of each part (3 + 3); "y": rows 0 and 1 of each part.
    assert_eq!(groups, [(2, 6), (4, 6)]);
    assert!(recs.iter().all(|rec| record_valid(&plan.record, rec, 5)));
}

/// A worker over zero files opens no stores and leaves no memory reserved.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_worker_zero_files_reserves_zero_bytes() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let runtime = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build()
            .expect("rt"),
    );
    let task_ctx = TaskContext::default().with_runtime(runtime);
    let fields = [("v", DataType::Int64, false)];
    let layout = KeyLayout::Empty;
    let spec = Arc::new(test_agg_spec(&fields, vec![], layout, (vec![], 1)));
    let plan = Arc::new(EngineAggPlan::try_compile(&spec).expect("compile"));
    let metrics = ExecutionPlanMetricsSet::new();
    let aborted = AtomicBool::new(false);
    let out = run_engine_ingest(
        &spec,
        &plan,
        &Arc::new(task_ctx),
        &metrics,
        &aborted,
        &CancellationToken::new(),
    )
    .await
    .expect("ingest");
    assert!(out.stores.is_empty());
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// A large input's phase plan, fitted to the unfiltered opening floor, opens
/// `T1` at first-batch size instead of its full phase storage while every
/// partition chain block still holds multiple records; a small plan's `T1`
/// stays within its own small storage. Every reservation is released on drop.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn open_t1_runtime_right_sizes_initial_storage_within_phase_plan() {
    use crate::aggregate_exec::key_layout::{FixedKeySchema, KeyLayout};
    use crate::engine::t1::T1_MIN_BLOCK_RECS;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let fixed = FixedKeySchema::try_new(&[(0, DataType::Int32, false)], 64, false).expect("f");
    let fields = [("k", DataType::Int32, false), ("v", DataType::Int64, true)];
    let layout = KeyLayout::FixedU32(fixed);
    let spec = Arc::new(test_agg_spec(&fields, vec![], layout, (vec![0, 1], 16)));
    let plan = Arc::new(EngineAggPlan::try_compile(&spec).expect("compile"));
    let facts = MachineFacts::reference();
    let phase = |rows, width, grant| {
        let mut p =
            T1Plan::plan_phase(&plan.record, rows, rows / 4, width, grant, facts).expect("phase");
        p.fit_open_bytes(&plan.record, super::t1_open_floor_bytes(&spec));
        p
    };
    let (large, small) = (phase(100_000_000, 16, 1 << 30), phase(8_192, 4, usize::MAX));
    assert!(large.worker_storage_bytes >= 16 << 20, "{large:?}");
    assert!(small.worker_storage_bytes <= (1 << 20));
    let mut ctx = WorkerLaunchCtx {
        worker_idx: 0,
        phase_plan: large,
        spec: Arc::clone(&spec),
        plan: Arc::clone(&plan),
        scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 16)),
        object_store: Arc::new(object_store::memory::InMemory::new()),
        vx_session: crate::vortex_scan::oracle_vortex_session(),
        pool: Arc::clone(&pool),
        disk_manager: Arc::new(
            datafusion::execution::disk_manager::DiskManagerBuilder::default()
                .build()
                .expect("disk manager"),
        ),
        cancel: CancellationToken::new(),
        shared_eval: Arc::new(SharedDictEvalRegistry::new(&pool)),
        column_dicts: Arc::new(ColumnDictAttempts::new(&pool)),
    };
    for phase_plan in [large, small] {
        ctx.phase_plan = phase_plan;
        let (pco_res, wctx, mut worker) = ctx.open_light_state();
        let rt = ctx.open_t1_runtime(8_192, &mut worker).expect("open_t1");
        let open_bytes = rt.t1_buf.buf.len() * 8;
        assert!(open_bytes <= phase_plan.worker_storage_bytes);
        let state = rt.t1_state.expect("state");
        assert_eq!(state.geo.pbits, phase_plan.common_pbits);
        assert!(state.geo.block_recs >= T1_MIN_BLOCK_RECS, "{:?}", state.geo);
        drop((rt, worker, wctx, pco_res));
        assert_eq!(pool.reserved(), 0);
    }
}

/// A pool that admits less than the phase's fitted opening refuses the worker
/// with `ResourcesExhausted` (charging nothing) instead of backing off to a
/// smaller opening that would keep the pinned bits with one-record blocks;
/// once the pool frees capacity the retry opens at the fitted floor with the
/// phase's partition routing.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn open_t1_runtime_refuses_below_fitted_floor_and_retries_with_phase_routing() {
    use crate::aggregate_exec::key_layout::{FixedKeySchema, KeyLayout};
    use crate::engine::t1::T1_MIN_BLOCK_RECS;
    use crate::resources::memory::RegionDepot;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer};
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let fixed = FixedKeySchema::try_new(&[(0, DataType::Int32, false)], 64, false).expect("f");
    let fields = [("k", DataType::Int32, false), ("v", DataType::Int64, true)];
    let spec = Arc::new(test_agg_spec(
        &fields,
        vec![],
        KeyLayout::FixedU32(fixed),
        (vec![0, 1], 16),
    ));
    let plan = Arc::new(EngineAggPlan::try_compile(&spec).expect("compile"));
    let facts = MachineFacts::reference();
    let mut phase = T1Plan::plan_phase(&plan.record, 100_000_000, 25_000_000, 16, 1 << 30, facts)
        .expect("phase");
    phase.fit_open_bytes(&plan.record, super::t1_open_floor_bytes(&spec));
    assert_eq!(phase.min_open_bytes, 512 << 10);
    let ctx = WorkerLaunchCtx {
        worker_idx: 0,
        phase_plan: phase,
        spec: Arc::clone(&spec),
        plan: Arc::clone(&plan),
        scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 16)),
        object_store: Arc::new(object_store::memory::InMemory::new()),
        vx_session: crate::vortex_scan::oracle_vortex_session(),
        pool: Arc::clone(&pool),
        disk_manager: Arc::new(
            datafusion::execution::disk_manager::DiskManagerBuilder::default()
                .build()
                .expect("disk manager"),
        ),
        cancel: CancellationToken::new(),
        shared_eval: Arc::new(SharedDictEvalRegistry::new(&pool)),
        column_dicts: Arc::new(ColumnDictAttempts::new(&pool)),
    };
    let (pco_res, wctx, mut worker) = ctx.open_light_state();
    let hog = MemoryConsumer::new("hog").register(&pool);
    let free = RegionDepot::region_bytes(phase.min_open_bytes) / 2;
    hog.try_grow((64 << 20) - pool.reserved() - free)
        .expect("hog");
    let before = pool.reserved();
    let refused = ctx
        .open_t1_runtime(8_192, &mut worker)
        .err()
        .expect("refused");
    assert!(
        matches!(refused, DataFusionError::ResourcesExhausted(_)),
        "{refused}"
    );
    assert_eq!(pool.reserved(), before, "a refused opening charges nothing");
    drop(hog);
    let rt = ctx.open_t1_runtime(8_192, &mut worker).expect("retry");
    assert!(rt.t1_buf.buf.len() * 8 >= phase.min_open_bytes);
    let geo = rt.t1_state.as_ref().expect("state").geo;
    assert_eq!(geo.pbits, phase.common_pbits);
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");
    drop((rt, worker, wctx, pco_res));
    assert_eq!(pool.reserved(), 0);
}

/// First batches that straddle a `T1` hash-table doubling (4,145/4,146 and
/// 4,289/4,290 rows of 64-byte records at nine pinned bits, where the raw
/// first-batch opening would leave one-record blocks at 4,146 through 4,289)
/// still open multi-record partition blocks under the phase's pinned
/// partition bits.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn open_t1_runtime_keeps_multi_record_blocks_across_table_doubling() {
    use crate::aggregate_exec::key_layout::{FixedKeySchema, KeyLayout};
    use crate::engine::t1::T1_MIN_BLOCK_RECS;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let fixed = FixedKeySchema::try_new(&[(0, DataType::Int32, false)], 64, false).expect("f");
    let fields = [
        ("k", DataType::Int32, false),
        ("v", DataType::Int64, true),
        ("w", DataType::Int64, true),
    ];
    let layout = KeyLayout::FixedU32(fixed);
    let spec = Arc::new(test_agg_spec(&fields, vec![], layout, (vec![0, 1, 2], 16)));
    let plan = Arc::new(EngineAggPlan::try_compile(&spec).expect("compile"));
    assert_eq!(plan.record.bytes(), 64);
    let facts = MachineFacts::reference();
    let mut phase = T1Plan::plan_phase(&plan.record, 100_000_000, 25_000_000, 16, 1 << 30, facts)
        .expect("phase");
    phase.fit_open_bytes(&plan.record, super::t1_open_floor_bytes(&spec));
    assert_eq!(phase.common_pbits, 9);
    let ctx = WorkerLaunchCtx {
        worker_idx: 0,
        phase_plan: phase,
        spec: Arc::clone(&spec),
        plan: Arc::clone(&plan),
        scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 16)),
        object_store: Arc::new(object_store::memory::InMemory::new()),
        vx_session: crate::vortex_scan::oracle_vortex_session(),
        pool: Arc::clone(&pool),
        disk_manager: Arc::new(
            datafusion::execution::disk_manager::DiskManagerBuilder::default()
                .build()
                .expect("disk manager"),
        ),
        cancel: CancellationToken::new(),
        shared_eval: Arc::new(SharedDictEvalRegistry::new(&pool)),
        column_dicts: Arc::new(ColumnDictAttempts::new(&pool)),
    };
    for rows in [4_145, 4_146, 4_160, 4_289, 4_290] {
        let (pco_res, wctx, mut worker) = ctx.open_light_state();
        let rt = ctx.open_t1_runtime(rows, &mut worker).expect("open_t1");
        let open_bytes = rt.t1_buf.buf.len() * 8;
        assert!(open_bytes >= phase.min_open_bytes, "{rows}: {open_bytes}");
        let geo = rt.t1_state.as_ref().expect("state").geo;
        assert_eq!(geo.pbits, phase.common_pbits, "{rows}");
        assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{rows}: {geo:?}");
        drop((rt, worker, wctx, pco_res));
        assert_eq!(pool.reserved(), 0);
    }
}

/// A keyless aggregate with 31 `AVG`s (a 512-byte record) whose 32 KiB
/// opening floor gives one-record blocks at the minimum partition bits opens
/// above that floor with multi-record blocks under a sufficient grant, while a
/// pool refusing that raised floor rejects the worker with
/// `ResourcesExhausted` instead of backing off to one-record blocks, and
/// every reservation is released.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn open_t1_runtime_raises_wide_record_floor_or_refuses_cleanly() {
    use crate::engine::t1::{PARTITION_MIN_BITS, T1_MIN_BLOCK_RECS};
    use crate::resources::memory::RegionDepot;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer};
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let names: Vec<String> = (0..32).map(|i| format!("c{i}")).collect();
    let fields: Vec<_> = names
        .iter()
        .map(|n| (n.as_str(), DataType::Int64, true))
        .collect();
    let cols = (0..32).collect();
    let mut spec = test_agg_spec(&fields, vec![], KeyLayout::Empty, (cols, 1));
    spec.aggs.pop();
    let spec = Arc::new(spec);
    let plan = Arc::new(EngineAggPlan::try_compile(&spec).expect("compile"));
    assert_eq!(plan.record.bytes(), 512);
    let facts = MachineFacts::reference();
    let mut phase =
        T1Plan::plan_phase(&plan.record, 100_000_000, 1, 16, 1 << 30, facts).expect("phase");
    phase.fit_open_bytes(&plan.record, super::t1_open_floor_bytes(&spec));
    assert_eq!(phase.common_pbits, PARTITION_MIN_BITS);
    assert!(phase.min_open_bytes > 32 << 10, "{phase:?}");
    let ctx = WorkerLaunchCtx {
        worker_idx: 0,
        phase_plan: phase,
        spec: Arc::clone(&spec),
        plan: Arc::clone(&plan),
        scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 16)),
        object_store: Arc::new(object_store::memory::InMemory::new()),
        vx_session: crate::vortex_scan::oracle_vortex_session(),
        pool: Arc::clone(&pool),
        disk_manager: Arc::new(
            datafusion::execution::disk_manager::DiskManagerBuilder::default()
                .build()
                .expect("disk manager"),
        ),
        cancel: CancellationToken::new(),
        shared_eval: Arc::new(SharedDictEvalRegistry::new(&pool)),
        column_dicts: Arc::new(ColumnDictAttempts::new(&pool)),
    };
    let (pco_res, wctx, mut worker) = ctx.open_light_state();
    let rt = ctx.open_t1_runtime(8_192, &mut worker).expect("open_t1");
    assert!(rt.t1_buf.buf.len() * 8 >= phase.min_open_bytes);
    let geo = rt.t1_state.as_ref().expect("state").geo;
    assert_eq!(geo.pbits, PARTITION_MIN_BITS);
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");
    drop(rt);
    let hog = MemoryConsumer::new("hog").register(&pool);
    let free = RegionDepot::region_bytes(phase.min_open_bytes) / 2;
    hog.try_grow((64 << 20) - pool.reserved() - free)
        .expect("hog");
    let before = pool.reserved();
    let refused = ctx.open_t1_runtime(8_192, &mut worker).err();
    let refused = refused.expect("refused");
    assert!(
        matches!(refused, DataFusionError::ResourcesExhausted(_)),
        "{refused}"
    );
    assert_eq!(pool.reserved(), before, "a refused opening charges nothing");
    drop((hog, worker, wctx, pco_res));
    assert_eq!(pool.reserved(), 0);
}

/// Gathers each of `ranges` of a dictionary value lane into owned run-end bits and validity.
///
/// # Panics
///
/// Panics if the lane does not open as a primitive dictionary lane or a gather fails.
fn gather_dict_value_tiles(
    codes: Vec<Option<u8>>,
    values: [Option<i64>; 3],
    ranges: &[std::ops::Range<usize>],
) -> Vec<(Vec<u64>, Vec<bool>)> {
    use crate::vortex_scan::dict_eval::DictValueLane;
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _, arrays::PrimitiveArray};
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let codes = PrimitiveArray::from_option_iter(codes).into_array();
    let values = PrimitiveArray::from_option_iter(values).into_array();
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
    );
    let mut window = FusedReservation::new("dict_values", &pool);
    let lane = DictValueLane::try_open(codes, &[], &values, &mut window, &mut ctx);
    let lane = lane.expect("open").expect("primitive dictionary lane");
    let mut storage = PreparedLaneStorage::new(None);
    let gather = |rows: &std::ops::Range<usize>| {
        let (mut bits, mut valid) = (vec![0; rows.len()], vec![false; rows.len()]);
        let (anc, out) = (vec![true; rows.len()], (&mut bits[..], &mut valid[..]));
        lane.gather_tile(rows.clone(), &anc, &mut storage, out)
            .expect("gather");
        (bits, valid)
    };
    ranges.iter().map(gather).collect()
}

/// Dictionary value lanes gathered as run-end tiles must group and fold `COUNT`, wrapping
/// `SUM`, and `AVG` exactly like generic Arrow tiles of the decoded values, across two
/// dictionaries, NULL codes, NULL entries, and tile boundaries, in every ingest mode.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn dict_value_tiles_fold_like_generic_arrow_across_dictionaries() {
    use arrow::array::{Array as _, Float64Array, Int64Array};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    /// Borrows one gathered `Int64` dictionary value tile as a run-end tile.
    fn lane((bits, valid): &(Vec<u64>, Vec<bool>)) -> TileCol<'_> {
        let ptype = vortex::dtype::PType::I64;
        TileCol::RunEnd { bits, valid, ptype }
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (plan, aggs) = build_numeric_tile_test_plan();
    let n = 1500_usize;
    let code = |r: usize| u8::try_from(r % 3).expect("code");
    let key_codes: Vec<_> = (0..n).map(|r| Some(code(r / 300))).collect();
    let val_codes: Vec<_> = (0..n).map(|r| (r % 7 != 0).then(|| code(r))).collect();
    let floats = Float64Array::from_iter((0..n).map(|r| (r % 5 != 0).then_some(r as f64)));
    let key_dicts = [[3, 7, -2].map(Some), [7, 11, 3].map(Some)];
    let val_dicts = [[5, -9, 1000].map(Some), [Some(i64::MAX), None, Some(-1)]];
    let (ranges, anc) = ([0..1024_usize, 1024..n], vec![true; 1024]);
    let decode = |codes: &[Option<u8>], dict: [Option<i64>; 3]| {
        Int64Array::from_iter(codes.iter().map(|c| c.and_then(|c| dict[usize::from(c)])))
    };
    let owned: Vec<_> = (key_dicts.into_iter().zip(val_dicts))
        .map(|(keys, vals)| {
            let k = gather_dict_value_tiles(key_codes.clone(), keys, &ranges);
            let v = gather_dict_value_tiles(val_codes.clone(), vals, &ranges);
            (k, v, decode(&key_codes, keys), decode(&val_codes, vals))
        })
        .collect();
    let run = |typed: bool, force: Option<bool>| {
        let mut tiles = Vec::new();
        for (k_tiles, v_tiles, k_arrow, v_arrow) in &owned {
            for (i, rows) in ranges.iter().enumerate() {
                let anc = &anc[..rows.len()];
                let generic = |arr| TileCol::Arrow {
                    arr,
                    offset: rows.start,
                    ancestor_valid: anc,
                };
                let (k, v) = if typed {
                    (lane(&k_tiles[i]), lane(&v_tiles[i]))
                } else {
                    (generic(k_arrow), generic(v_arrow))
                };
                tiles.push((vec![k, v, generic(&floats)], rows.len()));
            }
        }
        ingest_tiles_sorted((&plan, &aggs), &tiles, (force, false), &pool).0
    };
    for force in [None, Some(true), Some(false)] {
        assert_eq!(run(true, force), run(false, force));
    }
    let recs = run(true, None);
    let total = |slot: usize| {
        let off = plan.record.slots[slot].offset;
        recs.iter().map(|rec| rec[off]).sum::<u64>()
    };
    let valid_vals: usize = owned.iter().map(|o| o.3.len() - o.3.null_count()).sum();
    assert_eq!((total(0), total(1)), (2 * n as u64, valid_vals as u64));
}

/// Materializing a filtered window charges its canonical values and validity
/// to the span window before decoding, for both a filtered primitive span and
/// a dictionary with filtered codes: a pool one byte short refuses with
/// nothing reserved, and an exact pool yields exactly the window's rows while
/// holding the charge until the materialized window and its charge drop.
///
/// # Panics
///
/// Panics if fixture setup or an admitted materialization fails, or if a
/// refusal, materialized row, or pool balance differs from the expectation.
#[test]
fn filtered_window_admits_materialization_and_releases_with_window() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::FilterArray;

    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let n = 4 * TILE_ROWS;
    let keep = Mask::from_iter((0..n).map(|i| i % 2 == 0));
    let ints = PrimitiveArray::from_iter((0..n).map(|i| i64::try_from(i).expect("row")));
    let filtered = FilterArray::try_new(ints.into_array(), keep.clone()).expect("filter");
    let codes = PrimitiveArray::from_iter((0..n).map(|i| u16::try_from(i % 3).expect("code")));
    let codes = FilterArray::try_new(codes.into_array(), keep).expect("codes");
    let entries = PrimitiveArray::from_iter([5_i64, 6, 7]).into_array();
    let dict = DictArray::try_new(codes.into_array(), entries).expect("dict");
    let (start, len) = (8, n / 2 - 8);
    let rows = |value: fn(i64) -> i64| -> Vec<i64> {
        (start..start + len)
            .map(|r| value(2 * i64::try_from(r).expect("row")))
            .collect()
    };
    let cases: [(VortexArrayRef, usize, Vec<i64>); 2] = [
        (filtered.into_array(), size_of::<i64>(), rows(|v| v)),
        (dict.into_array(), size_of::<u16>(), rows(|v| 5 + v % 3)),
    ];
    for (array, width, want) in cases {
        let charge = len * width + len.div_ceil(8);
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge - 1));
        let mut window = FusedReservation::new("tight", &tight);
        let refused = materialize_filtered_window(&array, (start, len), &mut window, &mut ctx);
        assert!(matches!(
            refused,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(tight.reserved(), 0, "width={width}");

        let exact: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge));
        let mut window = FusedReservation::new("exact", &exact);
        let out = materialize_filtered_window(&array, (start, len), &mut window, &mut ctx)
            .expect("materialize")
            .expect("filtered window");
        assert_eq!(exact.reserved(), charge, "width={width}");
        let got = out.execute::<PrimitiveArray>(&mut ctx).expect("decode");
        assert_eq!(got.as_slice::<i64>(), want.as_slice(), "width={width}");
        drop((got, window));
        assert_eq!(exact.reserved(), 0, "width={width}");
    }
}

/// Two survivors at opposite ends of a bitpacked filter child force the
/// child's whole physical range to decode: a pool sized for the two selected
/// rows alone refuses with nothing reserved, while a pool fitting the child
/// decode succeeds and settles to the two-row output charge.
///
/// # Panics
///
/// Panics if fixture setup or an admitted materialization fails, or if a
/// refusal, materialized row, or pool balance differs from the expectation.
#[test]
fn filtered_window_admits_distant_survivor_child_decode() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::FilterArray;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;

    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let n = 4 * TILE_ROWS;
    let keep = Mask::from_iter((0..n).map(|i| i == 0 || i == n - 1));
    let values = PrimitiveArray::from_iter((0..n).map(|i| u32::try_from(i % 100).expect("row")));
    let packed = bitpack_encode(&values, 7, None, &mut ctx).expect("bitpack");
    let array = FilterArray::try_new(packed.into_array(), keep)
        .expect("filter")
        .into_array();
    let output = 2 * size_of::<u32>() + 1;
    let peak = output + n * size_of::<u32>() + n.div_ceil(8);

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(peak - 1));
    let mut window = FusedReservation::new("tight", &tight);
    let refused = materialize_filtered_window(&array, (0, 2), &mut window, &mut ctx);
    assert!(matches!(
        refused,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(tight.reserved(), 0);

    let exact: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(peak));
    let mut window = FusedReservation::new("exact", &exact);
    let out = materialize_filtered_window(&array, (0, 2), &mut window, &mut ctx)
        .expect("materialize")
        .expect("filtered window");
    assert_eq!(exact.reserved(), output);
    let got = out.execute::<PrimitiveArray>(&mut ctx).expect("decode");
    let last = u32::try_from((n - 1) % 100).expect("row");
    assert_eq!(got.as_slice::<u32>(), [0, last]);
    drop((got, window));
    assert_eq!(exact.reserved(), 0);
}

/// Launch context over `phase` for `spec`, on `pool`.
fn launch_ctx(
    spec: &Arc<VortexAggregateSpec>,
    phase: T1PhasePlan,
    pool: &Arc<dyn MemoryPool>,
) -> WorkerLaunchCtx {
    let plan = Arc::new(EngineAggPlan::try_compile(spec).expect("compile"));
    WorkerLaunchCtx {
        worker_idx: 0,
        phase_plan: phase,
        spec: Arc::clone(spec),
        plan,
        scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 16)),
        object_store: Arc::new(object_store::memory::InMemory::new()),
        vx_session: crate::vortex_scan::oracle_vortex_session(),
        pool: Arc::clone(pool),
        disk_manager: Arc::new(
            datafusion::execution::disk_manager::DiskManagerBuilder::default()
                .build()
                .expect("disk manager"),
        ),
        cancel: CancellationToken::new(),
        shared_eval: Arc::new(SharedDictEvalRegistry::new(pool)),
        column_dicts: Arc::new(ColumnDictAttempts::new(pool)),
    }
}

/// Phase storage under a grant that is not a whole number of depot regions
/// rounds down to a region multiple, so cold and warm (depot-reused)
/// openings are both charged within the worker's half of the grant.
///
/// # Panics
///
/// Panics if fixture setup fails or an opening's charge exceeds the half grant.
#[test]
fn open_t1_runtime_charges_within_unaligned_half_grant() {
    use crate::aggregate_exec::key_layout::{FixedKeySchema, KeyLayout};
    use crate::resources::memory::REGION_MIN;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    assert_eq!(super::region_floor_bytes(REGION_MIN - 1), REGION_MIN);
    assert_eq!(
        super::region_floor_bytes(3 * REGION_MIN - 8),
        2 * REGION_MIN
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let fixed = FixedKeySchema::try_new(&[(0, DataType::Int32, false)], 64, false).expect("f");
    let fields = [("k", DataType::Int32, false), ("v", DataType::Int64, true)];
    let layout = KeyLayout::FixedU32(fixed);
    let spec = Arc::new(test_agg_spec(&fields, vec![], layout, (vec![0, 1], 16)));
    let plan = EngineAggPlan::try_compile(&spec).expect("compile");
    let grant = (66 << 10) + 520;
    let facts = MachineFacts::reference();
    let mut phase = T1Plan::plan_phase(&plan.record, 8_192, 2_048, 4, grant, facts).expect("phase");
    assert_eq!(phase.worker_storage_bytes % REGION_MIN, 0, "{phase:?}");
    assert!(phase.worker_storage_bytes <= grant / 2, "{phase:?}");
    phase.fit_open_bytes(&plan.record, super::t1_open_floor_bytes(&spec));
    let ctx = launch_ctx(&spec, phase, &pool);
    for opening in ["cold", "warm"] {
        let (pco_res, wctx, mut worker) = ctx.open_light_state();
        let rt = ctx.open_t1_runtime(8_192, &mut worker).expect("open_t1");
        let charged = rt.t1_buf.res.reserved();
        assert!(charged > 0 && charged <= grant / 2, "{opening}: {charged}");
        drop((rt, worker, wctx, pco_res));
        assert_eq!(pool.reserved(), 0, "{opening}");
    }
}

/// A 31-`AVG` worker (32 projected columns, past the former 16-slot stack
/// buffers) admits its per-tile scratch at opening and ingests several tiles
/// without reallocating it, while a pool one byte short of that scratch
/// refuses the opening with every byte released.
///
/// # Panics
///
/// Panics if fixture setup or ingest fails, or a charge, buffer identity, or
/// refusal differs from the expectation.
#[test]
fn wide_worker_admits_tile_scratch_and_reuses_it_across_tiles() {
    use arrow::array::Int64Array;
    use arrow::datatypes::{Field, Schema};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer};
    use vortex::array::VortexSessionExecute as _;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let names: Vec<String> = (0..32).map(|i| format!("c{i}")).collect();
    let fields: Vec<_> = names
        .iter()
        .map(|n| (n.as_str(), DataType::Int64, true))
        .collect();
    let mut spec = test_agg_spec(&fields, vec![], KeyLayout::Empty, ((0..32).collect(), 1));
    spec.aggs.pop();
    let spec = Arc::new(spec);
    let record = EngineAggPlan::try_compile(&spec).expect("compile").record;
    let facts = MachineFacts::reference();
    let mut phase = T1Plan::plan_phase(&record, 100_000_000, 1, 16, 1 << 30, facts).expect("p");
    phase.fit_open_bytes(&record, super::t1_open_floor_bytes(&spec));
    let ctx = launch_ctx(&spec, phase, &pool);
    let (pco_res, wctx, mut worker) = ctx.open_light_state();
    let mut rt = ctx
        .open_t1_runtime(4 * TILE_ROWS, &mut worker)
        .expect("open_t1");
    let (t1_bytes, scratch) = (rt.t1_buf.res.reserved(), worker.scratch_res.reserved());
    assert!(
        scratch
            >= 31 * size_of::<crate::aggregate_exec::tile_ingest::PreparedAggOp<'_>>()
                + 32 * size_of::<TileCol<'_>>()
    );
    let ids = |w: &EngineWorkerState| (w.tile_cols.as_ptr().addr(), w.bufs.agg_ops.as_ptr().addr());
    let before = ids(&worker);
    let schema = Arc::new(Schema::new(
        names
            .iter()
            .map(|n| Field::new(n, DataType::Int64, true))
            .collect::<Vec<_>>(),
    ));
    let rows = i64::try_from(4 * TILE_ROWS).expect("tile row count fits in i64");
    let column: arrow::array::ArrayRef = Arc::new(Int64Array::from_iter(
        (0..rows).map(|v| (v % 5 != 0).then_some(v)),
    ));
    let rb = arrow::record_batch::RecordBatch::try_new(schema, vec![column; 32]).expect("rb");
    let mut vctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let mut sink = WorkerT1Sink {
        t1_state: &mut rt.t1_state,
        t1_storage: &mut rt.t1_buf.buf,
        store: &mut rt.store,
    };
    sink.with_t1(&record, |t1, store| {
        worker.ingest_arrow_batch(&rb, &mut vctx, t1, store)
    })
    .expect("ingest");
    assert_eq!(ids(&worker), before, "tile scratch reallocated");
    assert_eq!(worker.scratch_res.reserved(), scratch);
    drop((rt, worker, wctx, pco_res));
    assert_eq!(pool.reserved(), 0);

    let (pco_res, wctx, mut worker) = ctx.open_light_state();
    let hog = MemoryConsumer::new("hog").register(&pool);
    hog.try_grow((64 << 20) - pool.reserved() - t1_bytes - scratch + 1)
        .expect("hog");
    let before = pool.reserved();
    let refused = ctx
        .open_t1_runtime(4 * TILE_ROWS, &mut worker)
        .err()
        .expect("refused");
    assert!(
        matches!(refused, DataFusionError::ResourcesExhausted(_)),
        "{refused}"
    );
    assert_eq!(pool.reserved(), before);
    drop((hog, worker, wctx, pco_res));
    assert_eq!(pool.reserved(), 0);
}

/// The governed Arrow fallback aliases an Arrow slice of the target type
/// without charging, charges a primitive decode plus its cast before each
/// runs and holds both with the returned array, and refuses a pool one byte
/// short of that with nothing reserved.
///
/// # Panics
///
/// Panics if a conversion, charge, or refusal differs from the expectation.
#[test]
fn admitted_arrow_fallback_aliases_and_charges_decode_and_cast() {
    use arrow::array::Int32Array;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::VortexSessionExecute as _;

    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let none: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(0));
    let mut window = TrackedReservation::new("alias", &none);
    let arrow: ArrayRef = Arc::new(Int32Array::from_iter_values(0..64));
    let alias = VortexColumn::ArrowFallback {
        array: Arc::clone(&arrow),
        offset: 8,
        len: 16,
    };
    let got = vortex_col_to_arrow_slice_admitted(
        &alias,
        &DataType::Int32,
        (&mut window, &none),
        &mut ctx,
    )
    .expect("alias");
    assert_eq!(
        got.to_data().buffers()[0].as_ptr(),
        arrow.slice(8, 16).to_data().buffers()[0].as_ptr()
    );
    assert_eq!(none.reserved(), 0);

    let prim = VortexColumn::Primitive {
        array: PrimitiveArray::from_iter(0_i32..64),
        validity: Mask::AllTrue(64),
        offset: 8,
        len: 16,
    };
    let charge = 2 * (16 * size_of::<i64>() + 2);
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge - 1));
    let mut window = TrackedReservation::new("tight", &tight);
    let to_i64 = |window: &mut TrackedReservation, pool, ctx: &mut _| {
        vortex_col_to_arrow_slice_admitted(&prim, &DataType::Int64, (window, pool), ctx)
    };
    let refused = to_i64(&mut window, &tight, &mut ctx);
    assert!(matches!(
        refused,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop(window);
    assert_eq!(tight.reserved(), 0);
    let exact: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge));
    let mut window = TrackedReservation::new("exact", &exact);
    let got = to_i64(&mut window, &exact, &mut ctx).expect("cast");
    assert_eq!(got.data_type(), &DataType::Int64);
    assert_eq!((got.len(), exact.reserved()), (16, charge));
}

/// Engine group estimates keep a quarter of the rows for open-domain keys
/// but never exceed a string-free fixed key's packed domain, so small-domain
/// group-bys stop planning row-sized fanout; keyless aggregates form one
/// group and unknown rows stay unknown.
///
/// # Panics
///
/// Panics if a fixture schema cannot be built or an assertion does not hold.
#[test]
fn estimate_groups_caps_quarter_rows_by_fixed_key_domain() {
    use crate::aggregate_exec::key_layout::FixedKeySchema;
    let fixed = |specs: &[(usize, DataType, bool)]| {
        let schema = FixedKeySchema::try_new(specs, 64, false);
        KeyLayout::FixedU64(schema.unwrap_or_else(|| panic!("fixed key schema {specs:?}")))
    };
    let rows = 15_000_000;
    assert_eq!(estimate_groups(&KeyLayout::Empty, rows), 1);
    assert_eq!(
        estimate_groups(&fixed(&[(0, DataType::Int16, false)]), 0),
        0
    );
    assert_eq!(
        estimate_groups(&fixed(&[(0, DataType::Int16, false)]), rows),
        1 << 16
    );
    assert_eq!(
        estimate_groups(&fixed(&[(0, DataType::Int16, true)]), rows),
        1 << 17
    );
    assert_eq!(
        estimate_groups(&fixed(&[(0, DataType::Boolean, false)]), rows),
        2
    );
    assert_eq!(
        estimate_groups(&fixed(&[(0, DataType::Int64, false)]), rows),
        rows / 4
    );
    assert_eq!(
        estimate_groups(&fixed(&[(0, DataType::Int32, false)]), 40),
        16
    );
}

/// Checks `EngineAggPlan::try_compile` packing eligibility, exact `64`/`128`-bit
/// and non-int/null-side/3-col/`Count(col)` negative controls, and bit-63 tag
/// hygiene (dirty reuse, high occupied bit `62`, valid `[0, 0]` fp vs `NULL`).
///
/// # Panics
/// Panics if any compiled layout or string-image invariant fails.
#[test]
fn packed_str_null_eligibility_and_image_invariants() {
    use crate::aggregate_exec::key_layout::{FixedKeySchema, FixedPlusStrSchema, StrKeySchema};
    use DataType::{Boolean, Float64, Int8, Int16, Int32, Int64, Utf8};
    type S = (usize, DataType, bool);
    let elig: &[(&[S], usize, usize)] = &[
        (&[(0, Int8, false)], 1, 5),
        (&[(0, Int32, true)], 1, 5),
        (&[(0, Int64, true)], 2, 6),
        (&[(0, Int64, false), (1, Int16, false)], 2, 6),
        (&[(0, Int64, false), (1, Int32, true)], 2, 6),
    ];
    for &(cols, fw, rw) in elig {
        let p = dict_count_plan(cols);
        assert_eq!(
            (p.fixed_words, p.string_key_words(), p.record.words()),
            (fw, 2, rw)
        );
        let (tw, hi, mut r) = (fw - 1, (1_u64 << 62) | 0x1234, vec![u64::MAX; rw]);
        r[tw] = hi | (1_u64 << 63);
        p.write_string_image(&mut r, [0, 0], false);
        assert!(!p.string_is_null(&r) && r[tw] == hi && r[fw..fw + 2] == [0, 0]);
        p.write_string_image(&mut r, [9, 8], true);
        assert!(p.string_is_null(&r) && r[tw] == hi | (1_u64 << 63) && r[fw..fw + 2] == [0, 0]);
        p.write_string_image(&mut r, [11, 22], false);
        assert!(!p.string_is_null(&r) && r[tw] == hi && r[fw..fw + 2] == [11, 22]);
    }
    let e64 = dict_count_plan(&[(0, Int64, false)]);
    let mut r64 = [u64::MAX, 0, 0, 0, 1, 0];
    e64.write_string_image(&mut r64, [0, 0], false);
    assert_eq!(
        (e64.string_key_words(), e64.string_is_null(&r64), r64[0]),
        (3, false, u64::MAX)
    );
    e64.write_string_image(&mut r64, [9, 9], true);
    assert!(e64.string_is_null(&r64) && r64[0] == u64::MAX && r64[1..3] == [0, 0]);
    let e128 = dict_count_plan(&[(0, Int64, false), (1, Int64, false)]);
    assert_eq!((e128.string_key_words(), e128.record.words()), (3, 7));
    let raw = |fs: FixedKeySchema, aggs| {
        let str_col = StrKeySchema {
            proj_col: fs.cols.len(),
            data_type: Utf8,
            nullable: true,
        };
        let layout = KeyLayout::FixedPlusStr(FixedPlusStrSchema {
            fixed_schema: fs,
            str_col,
            output_order: vec![],
        });
        let spec = VortexAggregateSpec {
            aggs,
            ..test_agg_spec(&[], vec![], layout, (vec![], 1))
        };
        EngineAggPlan::try_compile(&spec)
            .expect("compile")
            .string_key_words()
    };
    let (ns, f64k, bk) = (
        [(0, Int64, true)],
        [(0, Float64, false)],
        [(0, Boolean, false)],
    );
    let c3 = [(0, Int16, false), (1, Int16, false), (2, Int16, false)];
    for (fs, cap, nside) in [
        (&ns[..], 64, true),
        (&f64k[..], 128, false),
        (&bk[..], 128, false),
        (&c3[..], 128, false),
    ] {
        assert_eq!(
            raw(
                FixedKeySchema::try_new(fs, cap, nside).expect("fs"),
                vec![AggKind::CountStar]
            ),
            3
        );
    }
    let cnt = AggKind::Count {
        proj_col: 0,
        input_type: Int32,
    };
    assert_eq!(
        raw(
            FixedKeySchema::try_new(&[(0, Int32, false)], 128, false).expect("i32"),
            vec![cnt]
        ),
        3
    );
}

/// Packed narrow (`3x5`) and wide (`4x6`) keep valid `[0, 0]` fp distinct from
/// `NULL` through `OwnerFold` (via `visit_owned_recs`), cancel cleanly, and
/// refuse a tight pool via `WorkerLaunchCtx::open_t1_runtime`.
///
/// # Panics
/// Panics if grouping, cancellation, or `T1` refusal differs.
#[test]
fn packed_zero_fp_vs_null_alternating_carry_cancel_and_refusal() {
    use crate::engine::owner::{InMemoryPartitionInput, fold_one_round_with_recovery};
    use crate::engine::region::{GroupKeyKind, OwnerPlan, ResultForm};
    use crate::engine::{FoldDesc, MINCODE_NONE};
    use crate::resources::memory::RegionDepot;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer};
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    for (col, hi) in [
        ((0, DataType::Int32, true), (1_u64 << 62) | 7),
        ((0, DataType::Int64, true), (1_u64 << 62) | 9),
    ] {
        let plan = dict_count_plan(&[col]);
        let (rw, kw) = (plan.record.words(), plan.record.key_words);
        let mut flat = Vec::with_capacity(4 * rw);
        for (is_null, rep) in [
            (false, 10_u64),
            (true, MINCODE_NONE),
            (false, 5),
            (true, MINCODE_NONE),
        ] {
            let mut rec = vec![u64::MAX; rw];
            rec[0] = if plan.fixed_words == 1 { hi } else { 42 };
            if plan.fixed_words == 2 {
                rec[1] = hi;
            }
            plan.write_string_image(&mut rec, [0, 0], is_null);
            (rec[kw], rec[kw + 1]) = (1, rep);
            flat.extend_from_slice(&rec);
        }
        let op = OwnerPlan {
            fold: FoldDesc::ordinary(plan.record.clone()),
            group_key: GroupKeyKind::Composite,
            groups: 0,
            rows: Some(4),
            pbits: 0,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: None,
        };
        let mut inp = InMemoryPartitionInput::new(rw);
        inp.push_block(0, flat);
        let (mut groups, cancel) = (Vec::new(), CancellationToken::new());
        fold_one_round_with_recovery("packed_fp", &op, &inp, &[0], &pool, &cancel, |out| {
            crate::aggregate_exec::execution::visit_owned_recs(
                &out,
                ResultForm::Runs,
                rw,
                &cancel,
                |r| {
                    groups.push((plan.string_is_null(r), r[kw], r[kw + 1]));
                    Ok(())
                },
            )
        })
        .expect("fold");
        groups.sort_unstable();
        assert_eq!(groups, vec![(false, 2, 5), (true, 2, MINCODE_NONE)]);
        cancel.cancel();
        assert!(
            fold_one_round_with_recovery("cancel", &op, &inp, &[0], &pool, &cancel, |_| Ok(()))
                .is_err()
        );
        let spec = Arc::new(test_agg_spec(&[], vec![], plan.layout, (vec![0, 1], 1)));
        let mut phase = T1Plan::plan_phase(
            &plan.record,
            100_000,
            10_000,
            1,
            1 << 26,
            MachineFacts::reference(),
        )
        .expect("phase");
        phase.fit_open_bytes(&plan.record, super::t1_open_floor_bytes(&spec));
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let ctx = launch_ctx(&spec, phase, &tight);
        let (pco, wctx, mut worker) = ctx.open_light_state();
        let hog = MemoryConsumer::new("hog").register(&tight);
        hog.try_grow(
            (64 << 20) - tight.reserved() - (RegionDepot::region_bytes(phase.min_open_bytes) - 1),
        )
        .expect("hog");
        assert!(matches!(
            ctx.open_t1_runtime(1_024, &mut worker),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        drop((hog, worker, wctx, pco));
        assert_eq!(tight.reserved(), 0);
    }
}

/// Collects sorted typed `(fixed_keys, Option<String>, count)` rows from
/// `batches`, keeping SQL `NULL` and `""` distinct without string formatting.
fn collect_typed_rows(
    batches: &[arrow::record_batch::RecordBatch],
    nf: usize,
) -> Vec<(Vec<Option<i64>>, Option<String>, i64)> {
    use arrow::array::{Array, Int32Array, Int64Array, StringArray};
    let mut rows = Vec::new();
    for b in batches {
        let s = b
            .column(nf)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let c = b
            .column(nf + 1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        for r in 0..b.num_rows() {
            let f = (0..nf)
                .map(|i| {
                    let a = b.column(i);
                    let i32v = |x: &dyn Array| {
                        i64::from(
                            x.as_any()
                                .downcast_ref::<Int32Array>()
                                .expect("i32")
                                .value(r),
                        )
                    };
                    (!a.is_null(r)).then(|| {
                        a.as_any()
                            .downcast_ref::<Int64Array>()
                            .map_or_else(|| i32v(a.as_ref()), |x| x.value(r))
                    })
                })
                .collect();
            rows.push((
                f,
                (!s.is_null(r)).then(|| s.value(r).to_owned()),
                c.value(r),
            ));
        }
    }
    rows.sort();
    rows
}

/// Writes two 8-row Vortex files with reordered dictionaries, independent
/// fixed/string NULLs, `""`, and `i64::MIN` high-bit keys, returning a table context.
///
/// # Errors
/// Returns Vortex encoding, object-store, or DataFusion registration errors.
async fn packed_parts_ctx() -> DataFusionResult<datafusion::prelude::SessionContext> {
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray as P, StructArray, VarBinViewArray};
    use vortex::file::WriteOptionsSessionExt as _;
    let (store, session) = (
        Arc::new(object_store::memory::InMemory::new()),
        crate::vortex_scan::oracle_vortex_session(),
    );
    let ext = |e: Box<dyn std::error::Error + Send + Sync>| DataFusionError::External(e);
    for p in 0..2_usize {
        let vals = [["beta", "", "alpha"], ["alpha", "beta", ""]][p];
        let off = u32::try_from(p).expect("p");
        let codes = (0..8_u32).map(|i| ((i + off) % 4 != 0).then(|| (i + off) % 3));
        let dict = DictArray::try_new(
            P::from_option_iter(codes).into_array(),
            VarBinViewArray::from_iter_str(vals).into_array(),
        )
        .map_err(|e| ext(e.into()))?
        .into_array();
        let kn = P::from_option_iter([
            None,
            None,
            None,
            Some(1_i32),
            Some(1),
            Some(i32::MIN),
            Some(i32::MIN),
            Some(i32::MAX),
        ]);
        let kw = P::from_option_iter([
            None,
            None,
            None,
            Some(i64::MIN),
            Some(i64::MIN),
            Some(i64::MAX),
            Some(0),
            Some(0),
        ]);
        let k64 = P::from_iter([i64::MIN, i64::MIN, i64::MIN, 0, 0, i64::MAX, -1, -1]);
        let k64b = P::from_iter([i64::MIN, i64::MIN, i64::MIN, i64::MIN, i64::MIN, 1, 2, 2]);
        let cols = vec![
            kn.into_array(),
            kw.into_array(),
            k64.into_array(),
            k64b.into_array(),
            dict,
        ];
        let v = vortex::array::validity::Validity::NonNullable;
        let st = StructArray::try_new(["kn", "kw", "k64", "k64b", "s"].into(), cols, 8, v)
            .map_err(|e| ext(e.into()))?
            .into_array();
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, st.to_array_stream())
            .await
            .map_err(|e| ext(e.into()))?;
        let path = object_store::path::Path::from(format!("parts/p{p}.vortex"));
        store.put(&path, bytes::Bytes::from(buf).into()).await?;
    }
    let rt = datafusion::execution::runtime_env::RuntimeEnvBuilder::new().build_arc()?;
    let url = url::Url::parse("memory://m1/").map_err(|e| ext(e.into()))?;
    rt.register_object_store(&url, store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
    let f = |name: &str, dt, n| Field::new(name, dt, n);
    let schema = Arc::new(Schema::new(vec![
        f("kn", DataType::Int32, true),
        f("kw", DataType::Int64, true),
        f("k64", DataType::Int64, false),
        f("k64b", DataType::Int64, false),
        f("s", DataType::Utf8, true),
    ]));
    let opts = ListingOptions::new(Arc::new(vortex_datafusion::VortexFormat::new(session)))
        .with_file_extension(".vortex");
    ctx.register_table(
        "t",
        Arc::new(ListingTable::try_new(
            ListingTableConfig::new(ListingTableUrl::parse("memory://m1/parts/")?)
                .with_listing_options(opts)
                .with_schema(schema),
        )?),
    )?;
    Ok(ctx)
}

/// Fused `VortexAggregateExec` parity across two Vortex files for packed
/// `3x5`, packed `4x6`, exact 64-bit (`i64::MIN`), and exact 128-bit keys.
///
/// # Errors
/// Returns fixture, planning, or execution errors.
///
/// # Panics
/// Panics if fused execution falls back or typed rows differ from DataFusion.
#[tokio::test]
async fn packed_and_exact_width_fixed_plus_str_match_datafusion_across_parts()
-> DataFusionResult<()> {
    use datafusion::physical_plan::{collect, displayable};
    let ctx = packed_parts_ctx().await?;
    for (sql, nf) in [
        ("SELECT kn, s, COUNT(*) AS c FROM t GROUP BY kn, s", 1),
        ("SELECT kw, s, COUNT(*) AS c FROM t GROUP BY kw, s", 1),
        ("SELECT k64, s, COUNT(*) AS c FROM t GROUP BY k64, s", 1),
        (
            "SELECT k64, k64b, s, COUNT(*) AS c FROM t GROUP BY k64, k64b, s",
            2,
        ),
    ] {
        let fused =
            crate::fused::fuse_vortex_plans(ctx.sql(sql).await?.create_physical_plan().await?);
        assert!(
            displayable(fused.as_ref())
                .indent(true)
                .to_string()
                .contains("VortexAggregateExec"),
            "{sql}"
        );
        let got = collect_typed_rows(&collect(fused, ctx.task_ctx()).await?, nf);
        let want = collect_typed_rows(
            &collect(
                ctx.sql(sql).await?.create_physical_plan().await?,
                ctx.task_ctx(),
            )
            .await?,
            nf,
        );
        assert_eq!(got, want, "{sql}");
    }
    Ok(())
}

include!("csa_tests.rs");
