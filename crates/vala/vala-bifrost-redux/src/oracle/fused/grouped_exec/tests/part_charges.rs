/// A retained Arrow fallback part stays charged (its payload plus its directory
/// slot) from registration through the packed merge index; a refused
/// registration leaves the directory and the charge unchanged; packing releases
/// the worker directory and charges the index instead; dropping the index
/// charges returns the pool to zero.
///
/// # Panics
///
/// Panics if a charge differs from the retained bytes.
#[test]
fn retained_fallback_parts_stay_charged_through_the_part_index() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let col: arrow::array::ArrayRef = Arc::new(StringArray::from(vec!["x".repeat(4_096); 16]));
    let payload = super::arrow_part_bytes(std::slice::from_ref(&col));
    let source = || super::RetainedPartSource::Arrow(Arc::clone(&col));
    let slot = size_of::<(u32, super::RetainedPartSource)>();
    let (mut dir, mut charge) = (Vec::new(), super::RetainedPartCharge::new(&pool));
    charge.push(&mut dir, 3, source(), payload).expect("admit");
    assert!(payload >= 16 * 4_096);
    assert_eq!(pool.reserved(), payload + 4 * slot);
    let refused = charge.push(&mut dir, 4, source(), 1 << 20);
    assert!(matches!(refused, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!((dir.len(), pool.reserved()), (1, payload + 4 * slot));
    let (index, charges) = super::pack_parts_table(5, vec![(dir, charge)], &pool, Some).expect("index");
    assert!(matches!(index[3], Some(super::RetainedPartSource::Arrow(_))));
    assert_eq!(pool.reserved(), payload + 5 * size_of::<Option<super::RetainedPartSource>>());
    drop((index, charges, col));
    assert_eq!(pool.reserved(), 0);
}

/// Builds a Top-16 FrontLight merge whose 64 candidates all tie on count, each
/// keyed by a distinct ~2 KiB dictionary entry, charged against `pool`.
///
/// # Panics
///
/// Panics if the fixture layout cannot be built.
fn tied_engine_merge(pool: &Arc<dyn MemoryPool>) -> (super::EngineMergeShared, Vec<super::EngineCandidateRow>, DictTopKSpec) {
    let (mut bytes, mut offsets) = (Vec::new(), vec![0_u32]);
    for i in 0..64_usize {
        bytes.extend_from_slice(format!("key-{i:04}-{}", "x".repeat(2_048)).as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("u32 offset"));
    }
    let flat = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict { offsets: vortex::buffer::Buffer::<u32>::from(offsets), bytes, is_sorted: true, empty_code: None, is_binary: false },
        reservation: None,
    }));
    let tk = DictTopKSpec { limit: 16, count_agg_idx: 0, key_tie_break: Some((false, false)) };
    let source = Arc::new(VortexSource::new(datafusion_datasource::TableSchema::from(survivor_input_schema()), VortexSession::empty()));
    let spec = Arc::new(FusedDictGroupSpec {
        file_scan_config: FileScanConfigBuilder::new(survivor_store_url(), Arc::clone(&source) as Arc<_>).build(),
        vortex_source: source,
        source_scan_col: 0,
        source_field: Arc::new(Field::new("k", DataType::Utf8, true)),
        key_expr: None,
        key_output_type: DataType::Utf8,
        output_mode: AggregateOutputMode::Single,
        aggs: vec![DictGroupAggKind::CountStar],
        output_schema: Arc::new(Schema::new(vec![Field::new("k", DataType::Utf8, true), Field::new("c", DataType::Int64, false)])),
        has_filter: false,
    });
    let layout = Arc::new(super::EngineCountLayout::try_new(&spec, Some(tk), None).expect("layout"));
    let cancel = CancellationToken::new();
    let shared = super::EngineMergeShared {
        stores: Vec::new(),
        parts_by_id: vec![Some(super::RetainedPartSource::Dict(DictValuesSlice::Flat(flat)))],
        layout,
        spec,
        pbits: super::FRONT_LIGHT_PBITS,
        top_k: Some(tk),
        global_floor: None,
        next_part: std::sync::atomic::AtomicUsize::new(0),
        cancel: cancel.clone(),
        cancel_flag: crate::oracle::engine::topk::CancelFlag::new(cancel),
        pool: Arc::clone(pool),
        work_diag: None,
        render_metrics: None,
    };
    let rep = |code| crate::oracle::engine::key::CodeRepresentative::new(0, code);
    let row = |code| super::EngineCandidateRow { is_null: false, count_star: 50, count_nonnull: 50, sort_cnt: 50, rep: rep(code), resolved_bytes: None };
    (shared, (0..64_u32).map(row).collect(), tk)
}

/// Resolving a 64-way cutoff tie for a Top-16 admits every tie candidate's key
/// copy, not only the winners', so the pool's peak covers all 64 payloads; the
/// emitted batch holds the 16 smallest keys in order and settles on its size.
///
/// # Panics
///
/// Panics if the peak charge, output order, or final charge differs.
#[test]
fn front_light_tie_resolution_charges_every_candidate_payload() {
    use crate::oracle::fused::test_support::PeakTrackingPool;
    let tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(64 << 20))));
    let pool: Arc<dyn MemoryPool> = Arc::clone(&tracker) as Arc<dyn MemoryPool>;
    let (shared, cands, tk) = tied_engine_merge(&pool);
    let out = super::reduce_and_emit_engine_top_k(cands, &shared, tk, &pool).expect("top-k");
    assert!(tracker.peak_reserved() >= 64 * 2_048, "peak {}", tracker.peak_reserved());
    let batch = out.into_batches().into_iter().next().expect("batch");
    let keys = batch.column(0).as_any().downcast_ref::<StringArray>().expect("utf8");
    let want: Vec<String> = (0..16).map(|i| format!("key-{i:04}-{}", "x".repeat(2_048))).collect();
    assert_eq!(keys.iter().map(|k| k.expect("key").to_owned()).collect::<Vec<_>>(), want);
    drop((batch, shared));
    assert_eq!(pool.reserved(), 0);
}

/// Worker tile scratch scales with key width and is admitted before it is
/// allocated: one and four keys charge exactly `5 KiB` per key, a pool that
/// admits two keys refuses four without allocating, and dropping the charge
/// settles the pool.
///
/// # Panics
///
/// Panics if a charge or refusal differs from the key width.
#[test]
fn front_worker_tile_scratch_charges_per_key_width() {
    let per_key = 1_024 * (size_of::<u32>() + size_of::<bool>());
    for nkeys in [1, 4] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let mut charge = super::RetainedPartCharge::new(&pool);
        let (codes, masks) = super::alloc_key_tile_scratch(nkeys, &mut charge).expect("admit");
        assert_eq!((codes.len(), masks.len(), pool.reserved()), (nkeys, nkeys, nkeys * per_key));
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 * per_key));
    let mut charge = super::RetainedPartCharge::new(&pool);
    let refused = super::alloc_key_tile_scratch(4, &mut charge);
    assert!(matches!(refused, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(pool.reserved(), 0, "a refused width allocates and charges nothing");
}

/// Repeated distinct nullable dictionaries share their retained validity
/// bitmaps (never an expanded per-entry copy) and charge the worker's growing
/// dictionary directory; a grant one byte short of that charged working set
/// refuses growth instead of allocating unaccounted, and every charge settles
/// on drop.
///
/// # Panics
///
/// Panics if fixture setup fails, a validity is copied, the directory is
/// uncharged, or the tight grant admits every dictionary.
#[test]
fn front_worker_repeated_nullable_dictionaries_share_validity_and_charge_directory() {
    use crate::oracle::engine::front_light::DictEntryValidity;
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::dtype::{DType, Nullability};

    let dicts: Vec<_> = (0..40)
        .map(|d| VarBinViewArray::from_iter([Some(format!("d{d}")), None], DType::Utf8(Nullability::Nullable)).into_array())
        .collect();
    let run = |limit: usize| {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let (spec, lay, shared) = make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], false, &pool);
        let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
        let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
        let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
        let admitted = dicts.iter().take_while(|v| w.ensure_cached_dict_binding(v, true).is_ok()).count();
        assert!(w.dict_cache.values().all(|c| matches!(c.dict_validity, DictEntryValidity::Bits(_))));
        let directory = crate::resources::hashmap_bytes::hashmap_backing_bytes::<super::DictIdentity, super::CachedWorkerDict>(w.dict_cache.capacity());
        assert!(w.part_charge.res.reserved() >= directory, "the directory is charged");
        let peak = pool.reserved();
        drop(w);
        drop(shared);
        assert_eq!(pool.reserved(), 0);
        (admitted, peak)
    };
    let (admitted, peak) = run(16 << 20);
    assert_eq!(admitted, dicts.len());
    assert!(run(peak - 1).0 < dicts.len(), "one byte short of the charged working set refuses growth");
}
