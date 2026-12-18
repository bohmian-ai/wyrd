/// Shared URL prefix used by [`front_coded_predicate_and_grouping_decode_each_dictionary_once`].
const FC_FP_ONCE_LONG_PREFIX: &str = "https://telemetry.wyrd.example.org/v1/workspaces/prod-us-east-1/segments/front-coded-shared-prefix/";
/// Dictionary cardinality used by the direct persisted OnPair+PCO contract check.
const FC_FP_ONCE_DIRECT_CARDINALITY: usize = 4_096;
/// Rows per dictionary slice in the SQL fingerprint-only test file.
const FC_FP_ONCE_SQL_ROWS_PER_SLICE: usize = 8_192;
/// Number of dictionary slices in the SQL fingerprint-only test file.
const FC_FP_ONCE_SQL_SLICES: usize = 2;
/// Distinct non-empty non-hot URL count in the SQL fingerprint-only test file.
const FC_FP_ONCE_SQL_DISTINCT_NON_EMPTY: usize = 2_048;
/// Number of dictionary slices in the consumer-state materialization test file.
const FC_CONSUMERS_SLICES: usize = 2;
/// Rows per dictionary slice in the consumer-state materialization test file.
const FC_CONSUMERS_ROWS_PER_SLICE: usize = 640;

/// Constructs a session-scoped [`FrontCodedDictCache`] bound to `pool`,
/// optional `cancel`, and optional `metadata_resources`.
fn fc_consumers_make_dict_cache(
    file_cache: &Arc<ImmutableFileCache>,
    pool: &Arc<dyn MemoryPool>,
    dict_map: &Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    cancel: Option<CancellationToken>,
    metadata: Option<OracleMetadataResources>,
) -> FrontCodedDictCache {
    let attempt = VortexAttemptContext::new();
    attempt.bind(cancel, Some(Arc::clone(pool)));
    FrontCodedDictCache::new(Arc::clone(file_cache), attempt, Arc::clone(dict_map))
        .with_metadata_resources(metadata)
}

/// Writes `batches` into a sealed front-coded Vortex file using compact
/// dictionary layout options with `slice_rows` per row block/segment.
///
/// # Panics
///
/// Panics if Arrow-to-Vortex conversion or Vortex sealing fails.
async fn fc_consumers_write_vortex_file(
    session: &VortexSession,
    schema: &Arc<Schema>,
    batches: Vec<RecordBatch>,
    slice_rows: usize,
    seal_name: &str,
) -> Bytes {
    let storage = storage_schema(schema);
    let strategy = WriteStrategyBuilder::from_session(session)
        .with_row_block_size(slice_rows)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(slice_rows)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: u32::try_from(slice_rows).expect("slice len fits u32"),
            },
            probe_len: slice_rows,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(slice_rows),
            sort_values: true,
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();

    let mut v_batches = Vec::with_capacity(batches.len());
    let mut dtype_opt = None;
    for batch in batches {
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch, &storage)
            .expect("arrow to vortex");
        if dtype_opt.is_none() {
            dtype_opt = Some(arr.dtype().clone());
        }
        v_batches.push(arr);
    }
    let mut sink = Vec::new();
    let mut writer = session
        .write_options()
        .include_nested_statistics()
        .with_strategy(strategy)
        .writer(&mut sink, dtype_opt.expect("dtype"));
    for arr in v_batches {
        writer.push(arr).await.expect("push slice");
    }
    let seal = crate::vortex::VortexSeal::new(schema, seal_name.to_owned(), *FIXTURE_TENANT, None);
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish vortex file");
    Bytes::from(sink)
}

/// Replaces leaf `MemTable` scans in `plan` with a `ProjectionExec` over
/// `base_scan` matching the leaf schema.
///
/// # Panics
///
/// Panics if a projected column is missing from `schema` or plan rewriting
/// fails.
fn fc_consumers_swap_memtable_with_scan(
    plan: Arc<dyn ExecutionPlan>,
    schema: &Arc<Schema>,
    base_scan: &Arc<dyn ExecutionPlan>,
) -> Arc<dyn ExecutionPlan> {
    plan.transform_up(|node| {
        if !node.children().is_empty() {
            return Ok(Transformed::no(node));
        }
        let cols = node
            .schema()
            .fields()
            .iter()
            .map(|f| {
                let idx = schema.index_of(f.name()).expect("col");
                datafusion::physical_expr::projection::ProjectionExpr::new(
                    Arc::new(datafusion::physical_expr::expressions::Column::new(
                        f.name(),
                        idx,
                    )),
                    f.name(),
                )
            })
            .collect::<Vec<_>>();
        Ok(Transformed::yes(Arc::new(
            datafusion::physical_plan::projection::ProjectionExec::try_new(
                cols,
                Arc::clone(base_scan),
            )?,
        )))
    })
    .expect("swap")
    .data
}

/// Shared logged-warehouse fixture for running fused Vortex SQL queries over a
/// single sealed front-coded test file.
struct FcConsumerSqlHarness {
    /// Temporary directory backing the warehouse.
    _dir: tempfile::TempDir,
    /// Logged warehouse storage.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Immutable file cache owned by `warehouse`.
    file_cache: Arc<ImmutableFileCache>,
    /// Table schema of the sealed file.
    schema: Arc<Schema>,
    /// Object path of the sealed file inside `warehouse`.
    path_str: String,
    /// Byte size of the sealed file.
    sealed_len: usize,
    /// Total logical row count across all slices.
    total_rows: usize,
}

impl FcConsumerSqlHarness {
    /// Writes `batches` as a sealed front-coded Vortex file into a fresh
    /// logged warehouse and returns the harness.
    ///
    /// # Panics
    ///
    /// Panics if file writing, tempdir creation, or object-store put fails.
    async fn from_batches(
        session: &VortexSession,
        schema: Arc<Schema>,
        batches: Vec<RecordBatch>,
        slice_rows: usize,
        path_str: &str,
        seal_name: &str,
    ) -> Self {
        let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        let file_bytes =
            fc_consumers_write_vortex_file(session, &schema, batches, slice_rows, seal_name).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let file_cache = Arc::clone(
            warehouse
                .storage()
                .immutable_file_cache()
                .expect("immutable_file_cache"),
        );
        let sealed_len = file_bytes.len();
        warehouse
            .storage()
            .objects()
            .put(&Path::from(path_str), file_bytes.into())
            .await
            .expect("put sealed file");
        Self {
            _dir: dir,
            warehouse,
            file_cache,
            schema,
            path_str: path_str.to_owned(),
            sealed_len,
            total_rows,
        }
    }

    /// Plans `sql` with filter/projection pushdown and `fuse_vortex_plans`,
    /// binds `pool` and an analytical grant, executes, and returns `(plan,
    /// batches)`.
    ///
    /// # Panics
    ///
    /// Panics if SQL planning, optimization, or execution fails.
    async fn run_sql(
        &self,
        sql: &str,
        pool: Arc<RecordingMemoryPool>,
    ) -> (Arc<dyn ExecutionPlan>, Vec<RecordBatch>) {
        let df_ctx = datafusion::prelude::SessionContext::new();
        df_ctx
            .register_table(
                "t",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(
                        Arc::clone(&self.schema),
                        vec![Vec::new()],
                    )
                    .expect("memtable"),
                ),
            )
            .expect("register");
        let opts = crate::resources::OracleSessionShape::for_test().config_options();
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            *FIXTURE_TENANT,
            &self.schema,
            true,
            None,
        );
        let base_scan = super::super::exec::hot_file_scan(
            source,
            vec![super::super::exec::HotFileSource {
                location: self.path_str.clone(),
                size_bytes: self.sealed_len,
                row_count: Some(u64::try_from(self.total_rows).expect("row count fits u64")),
                event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            }],
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            &self.schema,
            None,
            &Arc::new(opts.clone()),
            None,
        )
        .expect("base scan");
        let initial_plan = df_ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let swapped = fc_consumers_swap_memtable_with_scan(initial_plan, &self.schema, &base_scan);
        let filtered = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
            .optimize(swapped, &opts)
            .expect("filter pushdown");
        let projected =
            datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
                .optimize(filtered, &opts)
                .expect("projection pushdown");
        let fused = super::super::fused::fuse_vortex_plans(projected);
        let grant = super::super::bindings::OracleExecutionGrant::for_test(
            crate::oracle::QueryClass::Analytical,
        );
        bind_plan_attempt_context(
            fused.as_ref(),
            Some(grant.cancellation.clone()),
            Some(Arc::clone(&pool) as Arc<dyn MemoryPool>),
        );
        let task_ctx = super::super::bindings::bind_test_session(
            datafusion::prelude::SessionConfig::new(),
            pool,
            grant,
        );
        let batches = datafusion::physical_plan::collect(Arc::clone(&fused), task_ctx)
            .await
            .expect("collect sql");
        (fused, batches)
    }
}

/// Orders `Option<String>` values with `None` sorting after `Some(_)`, matching
/// SQL `ASC NULLS LAST`.
fn fc_consumers_cmp_opt_nulls_last(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// Extracts `(Option<String>, i64)` key-count pairs from `(url_col, count_col)`
/// across `batches`.
///
/// # Panics
///
/// Panics if the specified columns do not downcast to `StringArray` and
/// `Int64Array`.
fn fc_consumers_collect_url_counts(
    batches: &[RecordBatch],
    url_col: usize,
    count_col: usize,
) -> Vec<(Option<String>, i64)> {
    let mut out = Vec::new();
    for batch in batches {
        let urls = batch
            .column(url_col)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url utf8 column");
        let counts = batch
            .column(count_col)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count i64 column");
        for row in 0..batch.num_rows() {
            let key = (!urls.is_null(row)).then(|| urls.value(row).to_owned());
            out.push((key, counts.value(row)));
        }
    }
    out
}

/// Extracts `((user_id, Option<phrase>), count)` rows from a 3-column result
/// batch sequence.
///
/// # Panics
///
/// Panics if columns 0, 1, and 2 do not downcast to `Int64Array`,
/// `StringArray`, and `Int64Array`.
fn fc_consumers_collect_uid_phrase_counts(
    batches: &[RecordBatch],
) -> Vec<((i64, Option<String>), i64)> {
    let mut out = Vec::new();
    for batch in batches {
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid");
        let ps = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("phrase");
        let cs = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        for r in 0..batch.num_rows() {
            out.push((
                (
                    uids.value(r),
                    (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                ),
                cs.value(r),
            ));
        }
    }
    out
}

/// Sorts `(user_id, phrase) -> count` ground truth by `count DESC, user_id ASC,
/// phrase ASC NULLS LAST` and truncates to `limit`.
fn fc_consumers_sort_uid_phrase_counts(
    counts: HashMap<(i64, Option<String>), i64>,
    limit: usize,
) -> Vec<((i64, Option<String>), i64)> {
    let mut rows: Vec<((i64, Option<String>), i64)> = counts.into_iter().collect();
    rows.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| fc_consumers_cmp_opt_nulls_last(a.0.1.as_deref(), b.0.1.as_deref()))
    });
    rows.truncate(limit);
    rows
}

/// Sums the `full_string_fallback_rows` metric across every node in `plan`.
fn fc_consumers_find_fallback_rows(plan: &Arc<dyn ExecutionPlan>) -> usize {
    let mut total = 0_usize;
    let mut stack = vec![Arc::clone(plan)];
    while let Some(node) = stack.pop() {
        if let Some(metrics) = node.metrics() {
            for metric in metrics.iter() {
                if metric.value().name() == "full_string_fallback_rows" {
                    total = total.saturating_add(metric.value().as_usize());
                }
            }
        }
        for child in node.children() {
            stack.push(Arc::clone(child));
        }
    }
    total
}

/// Direct persisted OnPair+PCO front-coded dictionary fixture for testing
/// cross-query fingerprint reuse, eviction, owner isolation, and LRU pressure.
struct FcFpOnceDirectFixture {
    /// Expected dictionary strings (code 0 NULL, code 1 `""`, 2.. prefixed).
    direct_owned: Vec<Option<String>>,
    /// Persisted OnPair+PCO front-coded Vortex array for the primary slice.
    persisted_onpair_pco: vortex::array::ArrayRef,
    /// Shared metadata resource ledger under test.
    direct_metadata: OracleMetadataResources,
    /// Baseline process memory used before admitting test entries.
    direct_ledger_baseline: u64,
    /// Primary immutable file cache under test.
    direct_file_cache: Arc<ImmutableFileCache>,
    /// Recording query memory pool backing attempts.
    direct_pool: Arc<RecordingMemoryPool>,
    /// Trait-object handle to `direct_pool`.
    direct_pool_dyn: Arc<dyn MemoryPool>,
    /// Segment-to-dictionary slice mapping for the primary file.
    shared_dict_map: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    /// Expected `DictFingerprintTable` retained byte size.
    expected_table_bytes: usize,
    /// Expected governed entry charge in bytes.
    expected_entry_bytes: usize,
    /// Expected total resident charge (entry + initial map capacity) in bytes.
    expected_resident_bytes: usize,
}

impl FcFpOnceDirectFixture {
    /// Persists the 4,096-entry OnPair+PCO front-coded dictionary and computes
    /// its exact expected memory accounting charges.
    ///
    /// # Panics
    ///
    /// Panics if persistence fails.
    async fn new(build_session: &VortexSession) -> Self {
        let direct_owned: Vec<Option<String>> = (0..FC_FP_ONCE_DIRECT_CARDINALITY)
            .map(|i| match i {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("{FC_FP_ONCE_LONG_PREFIX}direct-entry-{i:05}")),
            })
            .collect();
        let direct_refs: Vec<Option<&[u8]>> = direct_owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let persisted_onpair_pco = persist_front_coded_onpair_pco(
            build_session,
            &direct_refs,
            false,
            "warehouse/fc_fp_once/direct_onpair_pco.vortex",
            11,
        )
        .await;
        let direct_metadata = crate::resources::OracleResources::for_test().metadata();
        let direct_ledger_baseline = direct_metadata.process_memory_used_bytes();
        let direct_file_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let direct_pool = RecordingMemoryPool::new(128 << 20);
        let direct_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&direct_pool) as Arc<dyn MemoryPool>;
        let mut dict_map = HashMap::new();
        dict_map.insert(
            (
                ObjectIdentity::from_path("warehouse/fc_fp_once/direct_onpair_pco.vortex", None),
                11_u32,
            ),
            (701_u32, 0_u32),
        );
        let expected_table_bytes =
            std::mem::size_of::<crate::storage::file_cache::DictFingerprintTable>()
                + FC_FP_ONCE_DIRECT_CARDINALITY * std::mem::size_of::<[u64; 2]>()
                + FC_FP_ONCE_DIRECT_CARDINALITY.div_ceil(8);
        let expected_byte_lengths_bytes =
            FC_FP_ONCE_DIRECT_CARDINALITY * std::mem::size_of::<u32>();
        let expected_entry_bytes = FrontCodedFingerprintsStore::entry_charged_bytes(
            expected_table_bytes,
            expected_byte_lengths_bytes,
            usize::try_from(persisted_onpair_pco.nbytes()).unwrap_or(0),
        );
        let expected_resident_bytes =
            expected_entry_bytes.saturating_add(FrontCodedFingerprintsStore::map_capacity_bytes(8));
        Self {
            direct_owned,
            persisted_onpair_pco,
            direct_metadata,
            direct_ledger_baseline,
            direct_file_cache,
            direct_pool,
            direct_pool_dyn,
            shared_dict_map: Arc::new(RwLock::new(dict_map)),
            expected_table_bytes,
            expected_entry_bytes,
            expected_resident_bytes,
        }
    }

    /// Verifies cold OnPair+PCO fingerprint table build, exact 16 B/code sizing,
    /// ledger charge, NULL/empty/prefixed hashes, and zero pool reservation on
    /// drop.
    ///
    /// # Panics
    ///
    /// Panics if decoding, sizing, hashing, or counter assertions fail.
    fn verify_cold_build(&self, exec_ctx: &mut vortex::array::ExecutionCtx) {
        let cold_fc = fc_consumers_make_dict_cache(
            &self.direct_file_cache,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );
        let cold_entry = cold_fc
            .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
            .expect("cold persisted OnPair+PCO fingerprint build");
        assert_eq!(cold_entry.table.len(), FC_FP_ONCE_DIRECT_CARDINALITY);
        assert_eq!(
            cold_entry.table.retained_bytes(),
            self.expected_table_bytes,
            "fingerprint table payload must be exact 16 B/code plus 1-bit validity mask"
        );
        assert_eq!(
            self.direct_file_cache
                .front_coded_fingerprints()
                .resident_bytes(),
            self.expected_resident_bytes,
            "governed cross-query fingerprint store must record exact entry + map capacity bytes"
        );
        assert_eq!(
            self.direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(self.direct_ledger_baseline),
            u64::try_from(self.expected_resident_bytes).expect("u64"),
            "OracleMetadataResources ledger must reflect exact resident entry + map capacity bytes"
        );
        assert!(!cold_entry.table.is_valid(0), "code 0 must remain NULL");
        assert_eq!(
            cold_entry.table.fp128(1),
            Some(fp128_bytes(b"")),
            "code 1 must hash empty string accurately"
        );
        assert_eq!(
            cold_entry.table.fp128(2_047),
            Some(fp128_bytes(
                self.direct_owned[2_047]
                    .as_deref()
                    .expect("entry")
                    .as_bytes()
            )),
            "high-cardinality shared-prefix entry must hash accurately"
        );
        drop(cold_entry);
        assert_eq!(
            self.direct_pool.reserved(),
            0,
            "cold fingerprint entry drop must settle query pool reservations to 0"
        );
        let direct_after_cold = self.direct_file_cache.dict_hot_path_stats();
        assert_eq!(direct_after_cold.fingerprint_only_builds, 1);
        assert_eq!(direct_after_cold.flat_dict_builds, 0);
        assert_eq!(direct_after_cold.direct_decode_payload_bytes, 0);
        assert_eq!(direct_after_cold.direct_decode_offset_bytes, 0);
    }

    /// Verifies warm cross-query reuse (0 rebuilds), borrower ledger retention
    /// across deliberate eviction, full settlement on borrower drop, and single
    /// rebuild after eviction.
    ///
    /// # Panics
    ///
    /// Panics if warm reuse, eviction accounting, or rebuild invariants fail.
    fn verify_warm_evict_and_rebuild(&self, exec_ctx: &mut vortex::array::ExecutionCtx) {
        let warm_fc = fc_consumers_make_dict_cache(
            &self.direct_file_cache,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );
        let warm_entry = warm_fc
            .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
            .expect("warm cross-query fingerprint reuse");
        assert_eq!(warm_entry.table.len(), FC_FP_ONCE_DIRECT_CARDINALITY);
        assert_eq!(self.direct_pool.reserved(), 0);
        assert_eq!(
            self.direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(self.direct_ledger_baseline),
            u64::try_from(self.expected_resident_bytes).expect("u64"),
            "warm cross-query reuse must not add ledger charge"
        );
        let direct_after_warm = self.direct_file_cache.dict_hot_path_stats();
        assert_eq!(
            direct_after_warm.fingerprint_only_builds, 1,
            "warm cross-query reuse must perform 0 additional fingerprint builds"
        );
        assert_eq!(direct_after_warm.flat_dict_builds, 0);
        assert_eq!(direct_after_warm.direct_decode_payload_bytes, 0);
        assert_eq!(direct_after_warm.direct_decode_offset_bytes, 0);

        self.direct_file_cache.front_coded_fingerprints().clear();
        assert_eq!(
            self.direct_file_cache
                .front_coded_fingerprints()
                .resident_bytes(),
            0,
            "invalidation must clear cache table immediately"
        );
        assert_eq!(
            self.direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(self.direct_ledger_baseline),
            u64::try_from(self.expected_entry_bytes).expect("u64"),
            "warm borrower must keep its entry MetadataReservation charged across eviction"
        );
        drop(warm_entry);
        assert_eq!(
            self.direct_metadata.process_memory_used_bytes(),
            self.direct_ledger_baseline,
            "dropping last warm borrower must release 100% of OracleMetadataResources ledger bytes"
        );

        let rebuild_fc = fc_consumers_make_dict_cache(
            &self.direct_file_cache,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );
        let rebuilt_entry = rebuild_fc
            .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
            .expect("rebuild after deliberate eviction");
        assert_eq!(rebuilt_entry.table.len(), FC_FP_ONCE_DIRECT_CARDINALITY);
        drop(rebuilt_entry);
        assert_eq!(self.direct_pool.reserved(), 0);
        assert_eq!(
            self.direct_file_cache
                .dict_hot_path_stats()
                .fingerprint_only_builds,
            2,
            "deliberate eviction must trigger exactly 1 rebuild"
        );
        assert_eq!(
            self.direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(self.direct_ledger_baseline),
            u64::try_from(self.expected_resident_bytes).expect("u64"),
            "rebuild must restore exact OracleMetadataResources ledger charge"
        );
    }

    /// Verifies that cancelled fingerprint preparation and tight memory-pool
    /// refusal fail cleanly and settle all reservations to zero.
    ///
    /// # Panics
    ///
    /// Panics if post-eviction settlement, cancellation, or refusal checks
    /// fail.
    fn verify_cancel_and_refusal(&self, exec_ctx: &mut vortex::array::ExecutionCtx) {
        self.direct_file_cache.front_coded_fingerprints().clear();
        assert_eq!(
            self.direct_metadata.process_memory_used_bytes(),
            self.direct_ledger_baseline,
            "post-rebuild invalidation must settle OracleMetadataResources ledger to baseline"
        );
        let cancelled_token = CancellationToken::new();
        cancelled_token.cancel();
        let cancel_fc = fc_consumers_make_dict_cache(
            &self.direct_file_cache,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            Some(cancelled_token),
            None,
        );
        assert!(
            cancel_fc
                .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
                .is_err(),
            "cancelled fingerprint preparation must fail"
        );
        assert_eq!(self.direct_pool.reserved(), 0);

        let tiny_pool = RecordingMemoryPool::new(512);
        let tiny_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&tiny_pool) as Arc<dyn MemoryPool>;
        let refusal_fc = fc_consumers_make_dict_cache(
            &self.direct_file_cache,
            &tiny_pool_dyn,
            &self.shared_dict_map,
            None,
            None,
        );
        assert!(
            refusal_fc
                .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
                .is_err(),
            "tight pool must refuse fingerprint build cleanly"
        );
        assert_eq!(
            tiny_pool.reserved(),
            0,
            "refused fingerprint build must settle pool reservations to 0"
        );
    }

    /// Verifies that both [`ImmutableFileCache::clear`] and dropping an
    /// [`ImmutableFileCache`] owner release 100% of resident fingerprint bytes
    /// immediately.
    ///
    /// # Panics
    ///
    /// Panics if ledger accounting diverges after `clear()` or drop.
    fn verify_ephemeral_clear_and_drop(&self, exec_ctx: &mut vortex::array::ExecutionCtx) {
        let ephemeral_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let eph_fc = fc_consumers_make_dict_cache(
            &ephemeral_cache,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );
        let eph_entry = eph_fc
            .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
            .expect("ephemeral build");
        drop(eph_entry);
        drop(eph_fc);
        assert_eq!(
            self.direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(self.direct_ledger_baseline),
            u64::try_from(self.expected_resident_bytes).expect("u64"),
            "ephemeral owner must charge exact resident bytes before drop"
        );
        ephemeral_cache.clear();
        assert_eq!(
            self.direct_metadata.process_memory_used_bytes(),
            self.direct_ledger_baseline,
            "ImmutableFileCache::clear must release 100% of resident fingerprint bytes"
        );

        let eph_fc2 = fc_consumers_make_dict_cache(
            &ephemeral_cache,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );
        let eph_entry2 = eph_fc2
            .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
            .expect("ephemeral rebuild before drop");
        drop(eph_entry2);
        drop(eph_fc2);
        assert!(
            self.direct_metadata.process_memory_used_bytes() > self.direct_ledger_baseline,
            "repopulated ephemeral owner must be resident before drop"
        );
        drop(ephemeral_cache);
        assert_eq!(
            self.direct_metadata.process_memory_used_bytes(),
            self.direct_ledger_baseline,
            "dropping ImmutableFileCache must release 100% of resident fingerprint bytes immediately"
        );
    }

    /// Verifies multi-owner isolation when two independent
    /// [`ImmutableFileCache`] owners share one [`OracleMetadataResources`]
    /// ledger.
    ///
    /// # Panics
    ///
    /// Panics if owner charges or independent drop cleanup diverge.
    fn verify_multi_owner_isolation(&self, exec_ctx: &mut vortex::array::ExecutionCtx) {
        let owner_a = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let owner_b = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let fc_a = fc_consumers_make_dict_cache(
            &owner_a,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );
        let fc_b = fc_consumers_make_dict_cache(
            &owner_b,
            &self.direct_pool_dyn,
            &self.shared_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );
        drop(
            fc_a.decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
                .expect("owner A build"),
        );
        drop(
            fc_b.decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
                .expect("owner B build"),
        );
        drop(fc_a);
        assert_eq!(
            self.direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(self.direct_ledger_baseline),
            u64::try_from(self.expected_resident_bytes * 2).expect("u64"),
            "two independent owners must charge 2x exact resident bytes"
        );
        drop(owner_a);
        assert_eq!(
            self.direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(self.direct_ledger_baseline),
            u64::try_from(self.expected_resident_bytes).expect("u64"),
            "dropping owner A must release only owner A's exact bytes"
        );
        assert_eq!(
            owner_b.front_coded_fingerprints().resident_count(),
            1,
            "owner B must remain warm after owner A drops"
        );
        drop(fc_b);
        drop(owner_b);
        assert_eq!(
            self.direct_metadata.process_memory_used_bytes(),
            self.direct_ledger_baseline,
            "dropping owner B must settle ledger to exact baseline"
        );
    }

    /// Verifies that tight [`OracleMetadataResources`] pressure triggers LRU
    /// eviction before admitting a second dictionary and settles to baseline on
    /// drop.
    ///
    /// # Panics
    ///
    /// Panics if persistence, pressure reservation, LRU eviction, or settlement
    /// fails.
    async fn verify_lru_eviction_under_pressure(
        &self,
        build_session: &VortexSession,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) {
        let direct_refs: Vec<Option<&[u8]>> = self
            .direct_owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let second_persisted = persist_front_coded_onpair_pco(
            build_session,
            &direct_refs,
            false,
            "warehouse/fc_fp_once/direct_onpair_pco_second.vortex",
            12,
        )
        .await;
        let mut lru_map = HashMap::new();
        lru_map.insert(
            (
                ObjectIdentity::from_path("warehouse/fc_fp_once/direct_onpair_pco.vortex", None),
                11_u32,
            ),
            (701_u32, 0_u32),
        );
        lru_map.insert(
            (
                ObjectIdentity::from_path(
                    "warehouse/fc_fp_once/direct_onpair_pco_second.vortex",
                    None,
                ),
                12_u32,
            ),
            (701_u32, 1_u32),
        );
        let lru_dict_map = Arc::new(RwLock::new(lru_map));
        let lru_owner = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let lru_fc = fc_consumers_make_dict_cache(
            &lru_owner,
            &self.direct_pool_dyn,
            &lru_dict_map,
            None,
            Some(self.direct_metadata.clone()),
        );

        let first = lru_fc
            .decode_front_coded_fingerprints_sync(&self.persisted_onpair_pco, exec_ctx)
            .expect("admit first lru entry");
        drop(first);
        assert_eq!(lru_owner.front_coded_fingerprints().resident_count(), 1);
        let snapshot = self.direct_metadata.snapshot().expect("resource snapshot");
        let free_room = snapshot
            .plan
            .managed_memory_bytes
            .saturating_sub(snapshot.governed_memory_used_bytes);
        let pressure_bytes = free_room.saturating_sub(self.expected_entry_bytes / 2);
        let pressure_hold = self
            .direct_metadata
            .try_reserve_metadata(pressure_bytes)
            .expect("pin oracle metadata headroom for LRU eviction test");

        let second = lru_fc
            .decode_front_coded_fingerprints_sync(&second_persisted, exec_ctx)
            .expect("second entry triggers LRU eviction of first");
        drop(second);
        assert_eq!(
            lru_owner.front_coded_fingerprints().resident_count(),
            1,
            "tight OracleMetadataResources pressure must evict the LRU entry before admitting the new one"
        );
        drop(pressure_hold);
        drop(lru_fc);
        drop(lru_owner);
        assert_eq!(
            self.direct_metadata.process_memory_used_bytes(),
            self.direct_ledger_baseline,
            "dropping LRU owner + pressure reservation must settle ledger to exact baseline"
        );
    }
}

/// Two-slice SQL batches and expected top-10 / `LIKE` URL count rows.
type FcFpOnceSqlBatches = (
    Vec<RecordBatch>,
    Vec<(Option<String>, i64)>,
    Vec<(Option<String>, i64)>,
);

/// Builds the two-slice SQL dataset and exact expected top-10 and `LIKE`
/// grouping results for
/// [`front_coded_predicate_and_grouping_decode_each_dictionary_once`].
///
/// # Panics
///
/// Panics if Arrow `RecordBatch` construction fails.
fn fc_fp_once_build_sql_batches(schema: &Arc<Schema>) -> FcFpOnceSqlBatches {
    let mut expected_counts: HashMap<Option<String>, i64> = HashMap::new();
    let mut expected_like_counts: HashMap<Option<String>, i64> = HashMap::new();
    let mut batches = Vec::with_capacity(FC_FP_ONCE_SQL_SLICES);
    for slice_idx in 0..FC_FP_ONCE_SQL_SLICES {
        let mut urls: Vec<Option<String>> = Vec::with_capacity(FC_FP_ONCE_SQL_ROWS_PER_SLICE);
        let mut counters: Vec<i64> = Vec::with_capacity(FC_FP_ONCE_SQL_ROWS_PER_SLICE);
        for row in 0..FC_FP_ONCE_SQL_ROWS_PER_SLICE {
            let global_row = slice_idx * FC_FP_ONCE_SQL_ROWS_PER_SLICE + row;
            let url_opt = if row < 320 {
                None
            } else if row < 760 {
                Some(String::new())
            } else if row < 1_400 {
                Some(format!(
                    "{FC_FP_ONCE_LONG_PREFIX}hot-shard-{:04}/landing",
                    row % 8
                ))
            } else {
                let key_id = (global_row - 1_400) % FC_FP_ONCE_SQL_DISTINCT_NON_EMPTY;
                Some(format!(
                    "{FC_FP_ONCE_LONG_PREFIX}shard-{key_id:04}/page-view"
                ))
            };
            *expected_counts.entry(url_opt.clone()).or_insert(0) += 1;
            if url_opt
                .as_deref()
                .is_some_and(|s| s.contains("hot-shard-0003"))
            {
                *expected_like_counts.entry(url_opt.clone()).or_insert(0) += 1;
            }
            urls.push(url_opt);
            counters.push(i64::try_from(global_row % 16).expect("counter fits i64"));
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(schema),
                vec![
                    Arc::new(StringArray::from(urls)),
                    Arc::new(Int64Array::from(counters)),
                ],
            )
            .expect("sql batch"),
        );
    }
    let mut expected_top10: Vec<(Option<String>, i64)> = expected_counts.into_iter().collect();
    expected_top10.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    expected_top10.truncate(10);
    let mut expected_like: Vec<(Option<String>, i64)> = expected_like_counts.into_iter().collect();
    expected_like.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    (batches, expected_top10, expected_like)
}

/// Verifies cold and consecutive warm eligible grouping queries run strictly on
/// the fingerprint-only path with zero `FlatDict` builds or fallback rows.
///
/// # Panics
///
/// Panics if result parity, fallback metrics, pool settlement, or cache build
/// invariants fail.
async fn fc_fp_once_verify_sql_cold_and_warm(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_top10: &[(Option<String>, i64)],
) {
    let grouping_sql =
        "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 10";

    let (cold_plan, cold_batches) = harness.run_sql(grouping_sql, Arc::clone(sql_pool)).await;
    assert_eq!(
        fc_consumers_collect_url_counts(&cold_batches, 0, 1),
        expected_top10,
        "cold eligible grouping must match exact ground truth including NULL and empty strings"
    );
    assert_eq!(
        fc_consumers_find_fallback_rows(&cold_plan),
        0,
        "eligible fingerprint-only grouping must have 0 full-string fallback rows"
    );
    assert_eq!(
        sql_pool.reserved(),
        0,
        "cold grouping scan must settle all query reservations to 0"
    );
    let stats_after_cold = harness.file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_after_cold.fingerprint_only_builds, FC_FP_ONCE_SQL_SLICES as u64,
        "cold eligible grouping must build exactly 1 fingerprint table per dictionary slice"
    );
    assert_eq!(
        stats_after_cold.flat_dict_builds, 0,
        "eligible fingerprint-only grouping must perform 0 FlatDict builds"
    );
    assert_eq!(
        stats_after_cold.direct_decode_payload_bytes, 0,
        "eligible fingerprint-only grouping must expand 0 FlatDict payload bytes"
    );
    assert_eq!(
        stats_after_cold.direct_decode_offset_bytes, 0,
        "eligible fingerprint-only grouping must expand 0 FlatDict offset bytes"
    );
    assert_eq!(
        harness.file_cache.flat_dicts_accounted_bytes(),
        (0, 0),
        "eligible fingerprint-only grouping must admit 0 FlatDict bytes"
    );

    let (warm_plan_1, warm_batches_1) = harness.run_sql(grouping_sql, Arc::clone(sql_pool)).await;
    assert_eq!(
        fc_consumers_collect_url_counts(&warm_batches_1, 0, 1),
        expected_top10
    );
    assert_eq!(fc_consumers_find_fallback_rows(&warm_plan_1), 0);
    assert_eq!(sql_pool.reserved(), 0);

    let const_grouping_sql = "SELECT 1 AS k, url, COUNT(*) AS c FROM t GROUP BY 1, url ORDER BY c DESC, url ASC LIMIT 10";
    let (warm_plan_2, warm_batches_2) = harness
        .run_sql(const_grouping_sql, Arc::clone(sql_pool))
        .await;
    assert_eq!(
        fc_consumers_collect_url_counts(&warm_batches_2, 1, 2),
        expected_top10
    );
    assert_eq!(fc_consumers_find_fallback_rows(&warm_plan_2), 0);
    assert_eq!(sql_pool.reserved(), 0);

    let stats_after_warm = harness.file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_after_warm.fingerprint_only_builds, FC_FP_ONCE_SQL_SLICES as u64,
        "consecutive warm eligible grouping queries must perform 0 additional fingerprint builds"
    );
    assert_eq!(stats_after_warm.flat_dict_builds, 0);
    assert_eq!(stats_after_warm.direct_decode_payload_bytes, 0);
    assert_eq!(stats_after_warm.direct_decode_offset_bytes, 0);
}

/// Verifies deliberate fingerprint-cache eviction releases exact
/// `OracleMetadataResources` bytes, triggers one rebuild per slice on the next
/// eligible query, and releases 100% of rebuilt bytes on final cleanup.
///
/// # Panics
///
/// Panics if ledger release, rebuild counters, or result parity fail.
async fn fc_fp_once_verify_sql_evict_and_cleanup(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_top10: &[(Option<String>, i64)],
) {
    let grouping_sql =
        "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 10";
    let sql_metadata = harness
        .warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata_resources");
    let resident_fp_bytes = harness
        .file_cache
        .front_coded_fingerprints()
        .resident_bytes();
    assert!(
        resident_fp_bytes > 0,
        "eligible grouping queries must retain governed resident fingerprint bytes"
    );
    let ledger_before_evict = sql_metadata.process_memory_used_bytes();
    harness.file_cache.front_coded_fingerprints().clear();
    let ledger_after_evict = sql_metadata.process_memory_used_bytes();
    assert_eq!(
        ledger_before_evict.saturating_sub(ledger_after_evict),
        u64::try_from(resident_fp_bytes).expect("u64"),
        "deliberate eviction must release exact resident fingerprint bytes from OracleMetadataResources"
    );

    let (evict_plan, evict_batches) = harness.run_sql(grouping_sql, Arc::clone(sql_pool)).await;
    assert_eq!(
        fc_consumers_collect_url_counts(&evict_batches, 0, 1),
        expected_top10
    );
    assert_eq!(fc_consumers_find_fallback_rows(&evict_plan), 0);
    assert_eq!(sql_pool.reserved(), 0);
    let stats_after_evict = harness.file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_after_evict.fingerprint_only_builds,
        (FC_FP_ONCE_SQL_SLICES * 2) as u64,
        "deliberate eviction must trigger exactly 1 fingerprint rebuild per evicted slice"
    );
    assert_eq!(stats_after_evict.flat_dict_builds, 0);
    assert_eq!(stats_after_evict.direct_decode_payload_bytes, 0);
    assert_eq!(stats_after_evict.direct_decode_offset_bytes, 0);

    let ledger_before_cleanup = sql_metadata.process_memory_used_bytes();
    let rebuilt_resident_bytes = harness
        .file_cache
        .front_coded_fingerprints()
        .resident_bytes();
    harness.file_cache.front_coded_fingerprints().clear();
    assert_eq!(
        ledger_before_cleanup.saturating_sub(sql_metadata.process_memory_used_bytes()),
        u64::try_from(rebuilt_resident_bytes).expect("u64"),
        "cleanup invalidation must release 100% of rebuilt fingerprint bytes"
    );
}

/// Verifies that a string-predicate `LIKE` grouping scan expands each
/// dictionary slice once on cold miss and reuses the cached `FlatDict` on warm
/// repeat.
///
/// # Panics
///
/// Panics if predicate parity, pool settlement, or `FlatDict` build count
/// checks fail.
async fn fc_fp_once_verify_sql_like_predicate(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_like: &[(Option<String>, i64)],
) {
    let pred_sql = "SELECT url, COUNT(*) AS c FROM t WHERE url LIKE '%hot-shard-0003%' GROUP BY url ORDER BY c DESC, url ASC LIMIT 10";
    let (_pred_cold_plan, pred_cold_batches) =
        harness.run_sql(pred_sql, Arc::clone(sql_pool)).await;
    assert_eq!(
        fc_consumers_collect_url_counts(&pred_cold_batches, 0, 1),
        expected_like,
        "predicate grouping scan must preserve exact string-predicate parity"
    );
    assert_eq!(sql_pool.reserved(), 0);
    let pred_cold_builds = harness.file_cache.dict_hot_path_stats().flat_dict_builds;
    assert_eq!(
        pred_cold_builds, FC_FP_ONCE_SQL_SLICES as u64,
        "predicate grouping scan must decode each dictionary slice once on cold miss"
    );

    let (_pred_warm_plan, pred_warm_batches) =
        harness.run_sql(pred_sql, Arc::clone(sql_pool)).await;
    assert_eq!(
        fc_consumers_collect_url_counts(&pred_warm_batches, 0, 1),
        expected_like
    );
    assert_eq!(sql_pool.reserved(), 0);
    assert_eq!(
        harness.file_cache.dict_hot_path_stats().flat_dict_builds,
        pred_cold_builds,
        "warm predicate grouping scan must reuse cached FlatDict with 0 rebuilds"
    );
}

/// Verifies that persisted `OnPair`+`Pco` front-coded dictionaries with
/// high cardinality, long shared prefixes, NULLs, and empty strings stay
/// strictly on the 16-byte-per-code fingerprint path for eligible grouping
/// SQL scans with zero `FlatDict` expansion, zero full-string fallback
/// rows, one cold build + zero warm rebuilds across consecutive queries,
/// exactly one rebuild per evicted identity after deliberate eviction,
/// exact result parity (including predicate queries that require string
/// bytes), and clean reservation settlement on success, cancellation, and
/// memory-pool refusal.
#[tokio::test]
async fn front_coded_predicate_and_grouping_decode_each_dictionary_once() {
    let build_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let direct = FcFpOnceDirectFixture::new(&build_session).await;
    let mut exec_ctx = build_session.create_execution_ctx();
    direct.verify_cold_build(&mut exec_ctx);
    direct.verify_warm_evict_and_rebuild(&mut exec_ctx);
    direct.verify_cancel_and_refusal(&mut exec_ctx);
    direct.verify_ephemeral_clear_and_drop(&mut exec_ctx);
    direct.verify_multi_owner_isolation(&mut exec_ctx);
    direct
        .verify_lru_eviction_under_pressure(&build_session, &mut exec_ctx)
        .await;

    let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
        Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    };
    let schema = Arc::new(Schema::new(vec![
        field_with_id("url", DataType::Utf8, true, 701),
        field_with_id("counter_id", DataType::Int64, false, 702),
    ]));
    let (batches, expected_top10, expected_like) = fc_fp_once_build_sql_batches(&schema);
    let harness = FcConsumerSqlHarness::from_batches(
        &build_session,
        schema,
        batches,
        FC_FP_ONCE_SQL_ROWS_PER_SLICE,
        "warehouse/fc_fp_once/sql_onpair_pco.vortex",
        "test-front-coded-fp-once",
    )
    .await;
    let sql_pool = RecordingMemoryPool::new(128 << 20);
    fc_fp_once_verify_sql_cold_and_warm(&harness, &sql_pool, &expected_top10).await;
    fc_fp_once_verify_sql_evict_and_cleanup(&harness, &sql_pool, &expected_top10).await;
    fc_fp_once_verify_sql_like_predicate(&harness, &sql_pool, &expected_like).await;
}

/// Ground-truth aggregate maps computed while generating the two-slice dataset
/// for [`front_coded_consumers_materialize_only_required_dictionary_state`].
struct FcConsumersGroundTruth {
    /// Expected `(user_id, phrase) -> COUNT(*)` map.
    u64_counts: HashMap<(i64, Option<String>), i64>,
    /// Expected `(user_id, phrase) -> COUNT(*)` map filtered by `phrase <> ''`.
    u64_nonempty: HashMap<(i64, Option<String>), i64>,
    /// Expected `(user_id, counter_id, phrase) -> (COUNT(*), SUM(metric))` map.
    u128_aggs: HashMap<(i64, i64, Option<String>), (i64, i64)>,
    /// Expected `phrase -> COUNT(*)` map for `FusedDictGroupExec`.
    dict_counts: HashMap<Option<String>, i64>,
    /// Expected `(user_id, phrase) -> COUNT(*)` map filtered by `LIKE '%needle-match%'`.
    like_counts: HashMap<(i64, Option<String>), i64>,
}

impl FcConsumersGroundTruth {
    /// Generates the two-slice test batches alongside their exact expected
    /// grouping aggregates.
    ///
    /// # Panics
    ///
    /// Panics if Arrow `RecordBatch` construction fails.
    fn build(schema: &Arc<Schema>) -> (Vec<RecordBatch>, Self) {
        let mut expected = Self {
            u64_counts: HashMap::new(),
            u64_nonempty: HashMap::new(),
            u128_aggs: HashMap::new(),
            dict_counts: HashMap::new(),
            like_counts: HashMap::new(),
        };
        let mut batches = Vec::with_capacity(FC_CONSUMERS_SLICES);
        for slice_idx in 0..FC_CONSUMERS_SLICES {
            let mut uids = Vec::with_capacity(FC_CONSUMERS_ROWS_PER_SLICE);
            let mut cids = Vec::with_capacity(FC_CONSUMERS_ROWS_PER_SLICE);
            let mut metrics = Vec::with_capacity(FC_CONSUMERS_ROWS_PER_SLICE);
            let mut phrases: Vec<Option<String>> = Vec::with_capacity(FC_CONSUMERS_ROWS_PER_SLICE);
            for i in 0..FC_CONSUMERS_ROWS_PER_SLICE {
                let uid = i64::try_from(i % 7).expect("uid");
                let cid = i64::try_from((i % 5) + 100).expect("cid");
                let metric = i64::try_from((i % 13) + 1).expect("metric");
                let phrase = match i % 16 {
                    0 => None,
                    1 => Some(String::new()),
                    2 => Some(format!(
                        "https://needle-match.example/s{slice_idx}/item-{}",
                        i % 4
                    )),
                    _ => Some(format!(
                        "https://search.example/s{slice_idx}/phrase-{:03}",
                        i % 24
                    )),
                };
                *expected
                    .u64_counts
                    .entry((uid, phrase.clone()))
                    .or_insert(0) += 1;
                if phrase.as_deref().is_some_and(|s| !s.is_empty()) {
                    *expected
                        .u64_nonempty
                        .entry((uid, phrase.clone()))
                        .or_insert(0) += 1;
                }
                let agg = expected
                    .u128_aggs
                    .entry((uid, cid, phrase.clone()))
                    .or_insert((0, 0));
                agg.0 += 1;
                agg.1 += metric;
                *expected.dict_counts.entry(phrase.clone()).or_insert(0) += 1;
                if phrase
                    .as_deref()
                    .is_some_and(|s| s.contains("needle-match"))
                {
                    *expected
                        .like_counts
                        .entry((uid, phrase.clone()))
                        .or_insert(0) += 1;
                }
                uids.push(uid);
                cids.push(cid);
                metrics.push(metric);
                phrases.push(phrase);
            }
            batches.push(
                RecordBatch::try_new(
                    Arc::clone(schema),
                    vec![
                        Arc::new(Int64Array::from(uids)),
                        Arc::new(Int64Array::from(cids)),
                        Arc::new(Int64Array::from(metrics)),
                        Arc::new(StringArray::from(phrases)),
                    ],
                )
                .expect("record batch"),
            );
        }
        (batches, expected)
    }
}

/// Verifies narrow `U64` `FixedPlusStr` `COUNT(*)` grouping exact parity and
/// pool settlement.
///
/// # Panics
///
/// Panics if the physical plan is not `VortexAggregateExec(FixedPlusStr)`,
/// results diverge, or pool reservations leak.
async fn fc_consumers_verify_fixed_plus_str_u64(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_u64_counts: HashMap<(i64, Option<String>), i64>,
) {
    let (plan_u64, batches_u64) = harness
        .run_sql(
            "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 15",
            Arc::clone(sql_pool),
        )
        .await;
    let plan_u64_str = datafusion::physical_plan::displayable(plan_u64.as_ref())
        .indent(true)
        .to_string();
    assert!(
        plan_u64_str.contains("VortexAggregateExec") && plan_u64_str.contains("FixedPlusStr"),
        "expected FixedPlusStr VortexAggregateExec:\n{plan_u64_str}"
    );
    let exp_u64 = fc_consumers_sort_uid_phrase_counts(expected_u64_counts, 15);
    let got_u64 = fc_consumers_collect_uid_phrase_counts(&batches_u64);
    assert_eq!(got_u64, exp_u64, "narrow U64 FixedPlusStr exact parity");
    drop(plan_u64);
    drop(batches_u64);
    assert_eq!(sql_pool.reserved(), 0);
}

/// Verifies narrow `U64` `FixedPlusStr` with emptiness predicate `phrase <> ''`
/// exact parity and pool settlement.
///
/// # Panics
///
/// Panics if results diverge or pool reservations leak.
async fn fc_consumers_verify_fixed_plus_str_nonempty(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_u64_nonempty: HashMap<(i64, Option<String>), i64>,
) {
    let (plan_ne, batches_ne) = harness
        .run_sql(
            "SELECT user_id, phrase, COUNT(*) AS c FROM t WHERE phrase <> '' GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 15",
            Arc::clone(sql_pool),
        )
        .await;
    let exp_ne = fc_consumers_sort_uid_phrase_counts(expected_u64_nonempty, 15);
    let got_ne = fc_consumers_collect_uid_phrase_counts(&batches_ne);
    assert_eq!(
        got_ne, exp_ne,
        "FixedPlusStr with phrase <> '' exact parity"
    );
    drop(plan_ne);
    drop(batches_ne);
    assert_eq!(sql_pool.reserved(), 0);
}

/// Verifies wide `U128` `FixedPlusStr` (`2x Int64`) with non-count aggregates
/// (`SUM`/`AVG`) exact parity and pool settlement.
///
/// # Panics
///
/// Panics if the plan is not `VortexAggregateExec(FixedPlusStr)`, results or
/// averages diverge, or pool reservations leak.
async fn fc_consumers_verify_fixed_plus_str_u128(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_u128_aggs: HashMap<(i64, i64, Option<String>), (i64, i64)>,
) {
    use arrow::array::Float64Array;

    let (plan_u128, batches_u128) = harness
        .run_sql(
            "SELECT user_id, counter_id, phrase, COUNT(*) AS c, SUM(metric) AS s, AVG(metric) AS a \
             FROM t GROUP BY user_id, counter_id, phrase ORDER BY c DESC, user_id ASC, counter_id ASC, phrase ASC LIMIT 15",
            Arc::clone(sql_pool),
        )
        .await;
    let plan_u128_str = datafusion::physical_plan::displayable(plan_u128.as_ref())
        .indent(true)
        .to_string();
    assert!(
        plan_u128_str.contains("VortexAggregateExec") && plan_u128_str.contains("FixedPlusStr"),
        "expected wide U128 FixedPlusStr VortexAggregateExec:\n{plan_u128_str}"
    );
    let mut exp_u128: Vec<_> = expected_u128_aggs.into_iter().collect();
    exp_u128.sort_by(|a, b| {
        b.1.0
            .cmp(&a.1.0)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| a.0.1.cmp(&b.0.1))
            .then_with(|| fc_consumers_cmp_opt_nulls_last(a.0.2.as_deref(), b.0.2.as_deref()))
    });
    exp_u128.truncate(15);
    let mut got_u128 = Vec::new();
    for batch in &batches_u128 {
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid");
        let cids = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cid");
        let ps = batch
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("phrase");
        let cs = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        let ss = batch
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("s");
        let avgs = batch
            .column(5)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a");
        for r in 0..batch.num_rows() {
            let c = cs.value(r);
            let s = ss.value(r);
            assert!((avgs.value(r) - (s as f64 / c as f64)).abs() < 1e-9);
            got_u128.push((
                (
                    uids.value(r),
                    cids.value(r),
                    (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                ),
                (c, s),
            ));
        }
    }
    assert_eq!(
        got_u128, exp_u128,
        "wide U128 FixedPlusStr + SUM/AVG exact parity"
    );
    drop(plan_u128);
    drop(batches_u128);
    assert_eq!(sql_pool.reserved(), 0);
}

/// Verifies `FusedDictGroupExec` compact Top-K grouping exact parity and pool
/// settlement.
///
/// # Panics
///
/// Panics if results diverge or pool reservations leak.
async fn fc_consumers_verify_fused_dict_group(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_dict_counts: HashMap<Option<String>, i64>,
) {
    let (plan_dict, batches_dict) = harness
        .run_sql(
            "SELECT phrase, COUNT(*) AS c FROM t GROUP BY phrase ORDER BY c DESC, phrase ASC LIMIT 10",
            Arc::clone(sql_pool),
        )
        .await;
    let mut exp_dict: Vec<(Option<String>, i64)> = expected_dict_counts.into_iter().collect();
    exp_dict.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| fc_consumers_cmp_opt_nulls_last(a.0.as_deref(), b.0.as_deref()))
    });
    exp_dict.truncate(10);
    let got_dict = fc_consumers_collect_url_counts(&batches_dict, 0, 1);
    assert_eq!(got_dict, exp_dict, "FusedDictGroupExec exact parity");
    drop(plan_dict);
    drop(batches_dict);
    assert_eq!(sql_pool.reserved(), 0);
}

/// Constructs a [`CachedFrontCodedFingerprintsEntry`] pinned to
/// `pinned_borrower` with a two-entry front-coded payload for post-eviction
/// decode verification.
fn fc_consumers_build_evicted_entry(
    pinned_borrower: Arc<ResidentFrontCodedFingerprints>,
    sql_pool: &Arc<RecordingMemoryPool>,
) -> CachedFrontCodedFingerprintsEntry {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinArray;
    use vortex::array::dtype::{DType, Nullability};

    let mut evict_fc_entry_1 = vec![6_u8]; // shared prefix "evict-"
    evict_fc_entry_1.extend_from_slice(b"survived");
    let evict_fc_arr = VarBinArray::from_iter(
        [
            Some(b"evict-first".as_slice()),
            Some(evict_fc_entry_1.as_slice()),
        ],
        DType::Utf8(Nullability::NonNullable),
    )
    .into_array();
    CachedFrontCodedFingerprintsEntry {
        table: Arc::clone(&pinned_borrower.table),
        byte_lengths: Arc::clone(&pinned_borrower.byte_lengths),
        raw_encoded: evict_fc_arr,
        empty_code: pinned_borrower.empty_code,
        extra_empty_codes: pinned_borrower.extra_empty_codes.clone(),
        block_memo: std::sync::Mutex::new(RestartBlockMemo::default()),
        pool: Some(Arc::clone(sql_pool) as Arc<dyn MemoryPool>),
        _reservation: None,
        resident: Some(pinned_borrower),
        #[cfg(test)]
        resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        resolve_metrics: Arc::new(
            crate::oracle::vortex_scan::FrontCodedResolveMetricsCollector::default(),
        ),
    }
}

/// Verifies representative borrower lifetime across
/// `FrontCodedFingerprintsStore::clear()`: a pinned borrower keeps its
/// `MetadataReservation` charged across eviction, resolves exact front-coded
/// bytes after eviction, and releases its exact bytes only when dropped.
///
/// # Panics
///
/// Panics if resident state, post-eviction decoding, or ledger release checks
/// fail.
fn fc_consumers_verify_representative_eviction_lifetime(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
) {
    let sql_metadata = harness
        .warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata_resources");
    let resident_bytes = harness
        .file_cache
        .front_coded_fingerprints()
        .resident_bytes();
    assert!(resident_bytes > 0);
    let pinned_borrower: Arc<ResidentFrontCodedFingerprints> = {
        let guard = harness
            .file_cache
            .front_coded_fingerprints()
            .state
            .lock()
            .expect("lock");
        let Some(entry) = guard
            .entries
            .values()
            .find_map(ResidentFingerprintSlot::fp128)
        else {
            panic!("resident fingerprint table");
        };
        Arc::clone(entry)
    };
    let pinned_entry_bytes = pinned_borrower.charged_bytes;
    let ledger_before_clear = sql_metadata.process_memory_used_bytes();
    harness.file_cache.front_coded_fingerprints().clear();
    let ledger_after_clear = sql_metadata.process_memory_used_bytes();
    assert!(
        ledger_after_clear
            > ledger_before_clear.saturating_sub(u64::try_from(resident_bytes).expect("u64")),
        "pinned borrower must keep its MetadataReservation alive across cache eviction"
    );
    assert!(!pinned_borrower.table.is_empty());
    let evicted_cached_entry = fc_consumers_build_evicted_entry(pinned_borrower, sql_pool);
    let mut scratch = evicted_cached_entry.resolution_scratch();
    let decoded_after_evict = evicted_cached_entry
        .with_resolved_entry_bytes(1, &mut scratch, |opt| opt.map(<[u8]>::to_vec))
        .expect("pinned borrower must decode exact entry bytes after cache eviction");
    drop(scratch);
    assert_eq!(
        decoded_after_evict.as_deref(),
        Some(b"evict-survived".as_slice()),
        "post-eviction lazy decode must reconstruct exact front-coded bytes"
    );
    assert_eq!(sql_pool.reserved(), 0);
    drop(evicted_cached_entry);
    let ledger_after_drop = sql_metadata.process_memory_used_bytes();
    assert_eq!(
        ledger_after_clear.saturating_sub(ledger_after_drop),
        u64::try_from(pinned_entry_bytes).expect("u64"),
        "dropping the last borrower must release its exact MetadataReservation bytes"
    );
    assert_eq!(
        ledger_before_clear.saturating_sub(ledger_after_drop),
        u64::try_from(resident_bytes).expect("u64"),
        "eviction + last borrower drop must settle 100% of resident fingerprint bytes"
    );
}

/// Verifies that a real-byte `LIKE` predicate consumer still materializes
/// `FlatDict` bytes with exact parity and zero leaked reservations.
///
/// # Panics
///
/// Panics if predicate parity, pool settlement, or `FlatDict` build checks
/// fail.
async fn fc_consumers_verify_like_predicate_expansion(
    harness: &FcConsumerSqlHarness,
    sql_pool: &Arc<RecordingMemoryPool>,
    expected_like_counts: HashMap<(i64, Option<String>), i64>,
) {
    let (plan_like, batches_like) = harness
        .run_sql(
            "SELECT user_id, phrase, COUNT(*) AS c FROM t WHERE phrase LIKE '%needle-match%' GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 10",
            Arc::clone(sql_pool),
        )
        .await;
    let exp_like = fc_consumers_sort_uid_phrase_counts(expected_like_counts, 10);
    let got_like = fc_consumers_collect_uid_phrase_counts(&batches_like);
    assert_eq!(got_like, exp_like, "real-byte LIKE predicate exact parity");
    drop(plan_like);
    drop(batches_like);
    assert_eq!(sql_pool.reserved(), 0);
    assert!(
        harness.file_cache.dict_hot_path_stats().flat_dict_builds >= FC_CONSUMERS_SLICES as u64,
        "real-byte LIKE consumer must still materialize FlatDict bytes"
    );
}

/// Builds a two-entry front-coded `VarBinArray` (`"collision-left-payload"` and
/// `"collision-right-payload"`) used by collision and tight-pool tests.
fn fc_consumers_make_collision_array() -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinArray;
    use vortex::array::dtype::{DType, Nullability};

    let mut fc_entry_1 = vec![10_u8]; // shared prefix "collision-"
    fc_entry_1.extend_from_slice(b"right-payload");
    VarBinArray::from_iter(
        [
            Some(b"collision-left-payload".as_slice()),
            Some(fc_entry_1.as_slice()),
        ],
        DType::Utf8(Nullability::NonNullable),
    )
    .into_array()
}

/// Decodes flushed `CompactFixed64StrKey` count groups using `decoder` into an
/// ordered `(fixed_key, decoded_bytes) -> count` map.
///
/// # Panics
///
/// Panics if lazy front-coded survivor decoding fails.
fn fc_consumers_collect_collision_groups(
    flushed_parts: &[Vec<
        crate::oracle::vortex_engine::partitions::FlushedPart<
            crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey,
        >,
    >],
    store: &crate::oracle::vortex_engine::german_str::StrStore<'_>,
    decoder: &mut crate::oracle::vortex_engine::german_str::StrOutputDecoder,
) -> std::collections::BTreeMap<(u64, Option<Vec<u8>>), u64> {
    let mut coll_groups: std::collections::BTreeMap<(u64, Option<Vec<u8>>), u64> =
        std::collections::BTreeMap::new();
    for part_vec in flushed_parts {
        for flushed in part_vec {
            for (i, &k) in flushed.keys.iter().enumerate() {
                let s = decoder
                    .with_decoded_bytes(store, k.str, |opt| opt.map(<[u8]>::to_vec))
                    .expect("decode colliding survivor");
                *coll_groups.entry((k.fixed, s)).or_insert(0) += flushed.accs[i].lo;
            }
        }
    }
    coll_groups
}

/// Verifies end-to-end `FixedPlusStr` forced 64-bit hash collision grouping on
/// `BorrowedDict::FrontCodedFingerprints`, lazy survivor decoding, and live
/// decoder scratch pool settlement.
///
/// # Panics
///
/// Panics if colliding keys coalesce, group counts diverge, or pool
/// accounting fails.
fn fc_consumers_verify_forced_hash_collision_grouping(build_session: &VortexSession) {
    use crate::oracle::vortex_engine::agg_state::{AggKind, ScatterSpec};
    use crate::oracle::vortex_engine::german_str::{
        GermanStr, SharedBorrowedDictRegistry, StrArena, StrComparisonScratch, StrOutputDecoder,
        StrStore,
    };
    use crate::oracle::vortex_engine::ingest::WorkerKeyState;
    use crate::oracle::vortex_engine::key_layout::{CompactFixed64StrKey, GroupKey};

    let fc_arr = fc_consumers_make_collision_array();
    let coll_pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
    );
    let coll_entry = Arc::new(
        CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[0xCAFE_BABE_u64, 1], [0xCAFE_BABE_u64, 2]].into_boxed_slice(),
                validity: None,
            },
            fc_arr.clone(),
        )
        .with_pool_for_test(Arc::clone(&coll_pool)),
    );
    let reg = SharedBorrowedDictRegistry::new(&coll_pool, false);
    let slot = reg
        .register_front_coded_fingerprints(&fc_arr, Arc::clone(&coll_entry), build_session)
        .expect("register front-coded fingerprints");
    let shared = reg.snapshot();
    let arena = StrArena::new();
    let store = StrStore::single(&shared, arena.as_slice());
    let k0 = CompactFixed64StrKey::new(
        42,
        GermanStr::from_fp128_dict_entry(slot, 0, 1),
        0xCAFE_BABE_u64,
    );
    let k1 = CompactFixed64StrKey::new(
        42,
        GermanStr::from_fp128_dict_entry(slot, 1, 2),
        0xCAFE_BABE_u64,
    );
    let mut cmp_scratch = StrComparisonScratch::default();
    assert!(
        !<CompactFixed64StrKey as GroupKey>::try_eq_key(k0, k1, &store, &mut cmp_scratch)
            .expect("eq"),
        "FixedPlusStr keys sharing fp_lo with distinct fp_hi must not coalesce"
    );

    let coll_aggs = [AggKind::CountStar];
    let coll_scatter = ScatterSpec::build(&coll_aggs);
    let mut coll_state = WorkerKeyState::<CompactFixed64StrKey>::new_with_pool(
        &coll_aggs,
        &coll_scatter,
        Some(&coll_pool),
    );
    coll_state.ingest_count_only_run(k0, 0xCAFE_BABE_u64, 3, &coll_aggs, &shared, &arena);
    coll_state.ingest_count_only_run(k1, 0xCAFE_BABE_u64, 2, &coll_aggs, &shared, &arena);
    coll_state.ingest_count_only_run(k0, 0xCAFE_BABE_u64, 4, &coll_aggs, &shared, &arena);
    let finished = coll_state.finish(0, &coll_aggs).expect("finish");
    let mut decoder = StrOutputDecoder::new();
    let coll_groups =
        fc_consumers_collect_collision_groups(&finished.flushed, &store, &mut decoder);
    assert_eq!(
        coll_groups.len(),
        2,
        "forced 64-bit collision must aggregate into 2 distinct FixedPlusStr groups"
    );
    assert_eq!(
        coll_groups.get(&(42, Some(b"collision-left-payload".to_vec()))),
        Some(&7)
    );
    assert_eq!(
        coll_groups.get(&(42, Some(b"collision-right-payload".to_vec()))),
        Some(&2)
    );
    drop(finished);
    drop(shared);
    drop(reg);
    drop(coll_entry);
    assert!(
        coll_pool.reserved() > 0,
        "live decoder front-coded scratch must stay charged until dropped"
    );
    drop(decoder);
    assert_eq!(coll_pool.reserved(), 0);
}

/// Verifies governed memory refusal before allocation on an 8-byte pool for
/// both lazy front-coded resolution and borrowed-dict registry slot growth.
///
/// # Panics
///
/// Panics if either operation succeeds instead of refusing or leaks pool
/// reservations.
fn fc_consumers_verify_tight_pool_refusal(build_session: &VortexSession) {
    let fc_arr = fc_consumers_make_collision_array();
    let zero_pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(8));
    let tight_entry = Arc::new(
        CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[0xCAFE_BABE_u64, 1], [0xCAFE_BABE_u64, 2]].into_boxed_slice(),
                validity: None,
            },
            fc_arr.clone(),
        )
        .with_pool_for_test(Arc::clone(&zero_pool)),
    );
    let mut tight_scratch = tight_entry.resolution_scratch();
    assert!(
        tight_entry
            .with_resolved_entry_bytes(0, &mut tight_scratch, |_| ())
            .is_err(),
        "8-byte pool must refuse lazy front-coded resolve before growing scratch"
    );
    drop(tight_scratch);
    assert_eq!(zero_pool.reserved(), 0);
    let tight_reg = crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry::new(
        &zero_pool, false,
    );
    let reg_err = tight_reg
        .register_front_coded_fingerprints(&fc_arr, Arc::clone(&tight_entry), build_session)
        .expect_err("8-byte pool must refuse slot vector growth before allocation");
    assert!(
        matches!(reg_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {reg_err:?}"
    );
    drop(tight_reg);
    assert_eq!(zero_pool.reserved(), 0);
}

/// Verifies that front-coded dictionary consumers across
/// `VortexAggregateExec` (`FixedPlusStr` narrow `U64` count-only, wide
/// `U128` headers + non-count aggregates `SUM`/`AVG`, and emptiness
/// predicates `<> ''`) and `FusedDictGroupExec` perform **0** full
/// `FlatDict` string payload expansions (`flat_dict_builds == 0`), while
/// full-payload consumers (real-byte predicates / `MIN(str)`) still
/// materialize exact bytes, with exact NULLs, empty strings, forced
/// collisions, representative lifetime across eviction, and zero leaked
/// reservations.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn front_coded_consumers_materialize_only_required_dictionary_state() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("counter_id", DataType::Int64, false),
        Field::new("metric", DataType::Int64, false),
        Field::new("phrase", DataType::Utf8, true),
    ]));
    let (batches, expected) = FcConsumersGroundTruth::build(&schema);
    let build_session = oracle_vortex_session();
    let harness = FcConsumerSqlHarness::from_batches(
        &build_session,
        schema,
        batches,
        FC_CONSUMERS_ROWS_PER_SLICE,
        "warehouse/fc_consumers/fixed_plus_str.vortex",
        "test-front-coded-consumers-only-required",
    )
    .await;
    let sql_pool = RecordingMemoryPool::new(128 << 20);

    fc_consumers_verify_fixed_plus_str_u64(&harness, &sql_pool, expected.u64_counts).await;
    fc_consumers_verify_fixed_plus_str_nonempty(&harness, &sql_pool, expected.u64_nonempty).await;
    fc_consumers_verify_fixed_plus_str_u128(&harness, &sql_pool, expected.u128_aggs).await;
    fc_consumers_verify_fused_dict_group(&harness, &sql_pool, expected.dict_counts).await;

    // Zero FlatDict payload expansions across ALL fingerprint-only consumers.
    let stats_fp_only = harness.file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_fp_only.flat_dict_builds, 0,
        "VortexAggregateExec FixedPlusStr (U64/U128/non-count/emptiness) and FusedDictGroupExec must perform 0 FlatDict payload expansions"
    );
    assert_eq!(
        stats_fp_only.direct_decode_payload_bytes, 0,
        "0 FlatDict payload bytes may be expanded by fingerprint-only consumers"
    );
    assert!(
        stats_fp_only.fingerprint_only_builds >= FC_CONSUMERS_SLICES as u64,
        "fingerprint-only consumers must populate FrontCodedFingerprintsStore"
    );

    fc_consumers_verify_representative_eviction_lifetime(&harness, &sql_pool);
    fc_consumers_verify_like_predicate_expansion(&harness, &sql_pool, expected.like_counts).await;
    fc_consumers_verify_forced_hash_collision_grouping(&build_session);
    fc_consumers_verify_tight_pool_refusal(&build_session);
}

/// Persists a 1-column `Struct(phrase: Dict(VarBinView))` Vortex file of
/// `rows` rows over `dict_len` entries into `store` at `path` with full
/// `UncompressedSizeInBytes` footer statistics and returns its `ObjectMeta`
/// alongside the eager canonical `VarBinViewArray` ground truth.
///
/// # Panics
///
/// Panics if dictionary array construction, flat writing, object-store writes,
/// or eager canonicalization fail.
async fn persist_late_gather_dict_file(
    session: &VortexSession,
    store: &Arc<dyn ObjectStore>,
    path: &str,
    dict_len: usize,
    rows: usize,
) -> (ObjectMeta, vortex::array::arrays::VarBinViewArray) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;

    let dict_owned: Vec<String> = (0..dict_len)
        .map(|i| format!("late-gather-dictionary-entry-{i:04}-payload-bytes"))
        .collect();
    let values = VarBinViewArray::from_iter_str(dict_owned.iter().map(String::as_str)).into_array();
    let codes: Vec<u32> = (0..rows)
        .map(|r| u32::try_from((r * 17) % dict_len).expect("code fits u32"))
        .collect();
    let dict_arr = DictArray::try_new(
        PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable).into_array(),
        values,
    )
    .expect("dict array")
    .into_array();
    let mut exec_ctx = session.create_execution_ctx();
    let eager_canonical = dict_arr
        .clone()
        .execute::<VarBinViewArray>(&mut exec_ctx)
        .expect("eager canonical");
    let struct_arr = StructArray::try_new(
        FieldNames::from(["phrase"]),
        vec![dict_arr],
        rows,
        Validity::NonNullable,
    )
    .expect("struct array")
    .into_array();

    let mut persisted_buf = Vec::new();
    session
        .write_options()
        .with_strategy(Arc::new(FlatLayoutStrategy::default()))
        .write(&mut persisted_buf, struct_arr.to_array_stream())
        .await
        .expect("write dict file");
    let obj_path = Path::from(path);
    store
        .put(&obj_path, Bytes::from(persisted_buf).into())
        .await
        .expect("put dict file");
    let meta = store.head(&obj_path).await.expect("head dict file");
    (meta, eager_canonical)
}

/// Verifies a short dense production `Phase2GatherContext` request below the
/// minimum sample span remains in `AdaptiveGranuleMode::Gather` with zero
/// whole-granule transitions and settles its owning pool to zero on drop.
///
/// # Panics
///
/// Panics if production Phase-2 fetching, adaptive snapshot assertions, or
/// memory-pool settlement fail.
async fn g4_assert_short_dense_remains_gather(
    store: &Arc<dyn ObjectStore>,
    meta: &ObjectMeta,
    schema: &SchemaRef,
    file_id: ObjectIdentity,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use vortex::session::SessionExt as _;

    let session = oracle_vortex_session()
        .fork()
        .with_some(crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession::new());
    let pf = PartitionedFile::from(meta.clone());
    let opened = Arc::new(
        open_session_vortex_file(&session, store, &pf)
            .await
            .expect("open short dense dict file"),
    );
    let pool = RecordingMemoryPool::new(64 << 20);
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let mut harness = crate::oracle::fused::top_k_scan::Phase2PositionalGatherHarness::new(
        Arc::clone(store),
        session.clone(),
        pf,
        opened,
        Arc::clone(schema),
        &pool_dyn,
    );
    let short_positions: Vec<u64> = (0..512_u64).collect();
    let (batch, batch_bytes) = harness
        .fetch_positions(&short_positions, 0)
        .await
        .expect("short dense phase2 fetch");
    assert_eq!(batch.num_rows(), 512);
    assert!(batch_bytes > 0 && pool.reserved() >= batch_bytes);

    let lane_session = session
        .get_opt::<crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession>()
        .expect("lane session");
    let snap = lane_session
        .granule_snapshot(file_id, 0, 0)
        .expect("granule 0 snapshot");
    assert_eq!(snap.mode, AdaptiveGranuleMode::Gather);
    assert_eq!(snap.whole_decode_count, 0);
    let report = lane_session
        .adaptive_report(file_id, 0)
        .expect("adaptive report");
    assert_eq!(report.transitions_to_whole, 0);
    assert_eq!(report.decoded_coverage_rows, 0);

    lane_session.clear();
    drop(batch);
    drop(harness);
    assert_eq!(pool.reserved(), 0);
}

/// Issues full dense 512-row production `Phase2GatherContext` waves over the
/// live `harness`, asserting exact parity with `eager_canonical` and verifying
/// a single automatic `Gather -> WholeGranule` crossover reused by subsequent
/// waves.
///
/// # Panics
///
/// Panics if fetching, parity, or crossover telemetry assertions fail.
async fn g4_assert_dense_waves_crossover(
    harness: &mut crate::oracle::fused::top_k_scan::Phase2PositionalGatherHarness,
    lane_session: &crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession,
    file_id: ObjectIdentity,
    eager_canonical: &vortex::array::arrays::VarBinViewArray,
    rows: usize,
    held_base_bytes: usize,
) {
    use arrow::array::StringArray;

    for start in (0..rows).step_by(512) {
        let wave: Vec<u64> = (start..(start + 512).min(rows))
            .map(|p| u64::try_from(p).expect("fits u64"))
            .collect();
        let (batch, _) = harness
            .fetch_positions(&wave, held_base_bytes)
            .await
            .expect("adaptive dense phase2 wave");
        assert_eq!(batch.num_rows(), wave.len());
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8 phase2 output");
        for (idx, &pos) in wave.iter().enumerate() {
            assert_eq!(
                col.value(idx).as_bytes(),
                eager_canonical
                    .bytes_at(usize::try_from(pos).expect("fits usize"))
                    .as_slice()
            );
        }
    }
    let after_dense = lane_session
        .granule_snapshot(file_id, 0, 0)
        .expect("granule 0 after dense");
    assert_eq!(after_dense.mode, AdaptiveGranuleMode::WholeGranule);
    assert_eq!(
        after_dense.whole_decode_count, 1,
        "crossover must populate the whole granule strictly once"
    );
    assert!(
        after_dense.whole_reuse_count >= 4,
        "subsequent waves after crossover must reuse populated granule: {after_dense:?}"
    );
    assert_eq!(after_dense.decoded_rows, rows);
    let report = lane_session
        .adaptive_report(file_id, 0)
        .expect("adaptive report");
    assert_eq!(report.transitions_to_whole, 1);
    assert_eq!(report.whole_granules_decoded, 1);
    assert_eq!(report.total_whole_decode_ops, 1);
    assert_eq!(report.decoded_coverage_rows, rows);
}

/// Asserts column 0 of `batch` equals `eager_canonical` at every `positions` index.
///
/// # Panics
///
/// Panics if the column type or any gathered byte slice disagrees.
fn assert_utf8_gather_matches_canonical(
    batch: &RecordBatch,
    positions: &[u64],
    eager_canonical: &vortex::array::arrays::VarBinViewArray,
    context: &str,
) {
    use arrow::array::StringArray;

    let col = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 gathered column");
    for (idx, &pos) in positions.iter().enumerate() {
        assert_eq!(
            col.value(idx).as_bytes(),
            eager_canonical
                .bytes_at(usize::try_from(pos).expect("fits usize"))
                .as_slice(),
            "{context}: row {pos} mismatch"
        );
    }
}

/// Verifies tight-pool refusal during Phase-2 positional scratch/payload
/// pre-admission returns `ResourcesExhausted` and leaves `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if admission unexpectedly succeeds or leaks reserved bytes.
async fn g4_assert_tight_pool_positional_refusal(
    store: &Arc<dyn ObjectStore>,
    pf: PartitionedFile,
    opened: Arc<vortex::file::VortexFile>,
    schema: &SchemaRef,
    positions: &[u64],
) {
    use datafusion::execution::memory_pool::MemoryPool;

    let tight_pool = RecordingMemoryPool::new(512);
    let tight_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
    let tight_session = oracle_vortex_session()
        .fork()
        .with_some(crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession::new());
    let mut tight_harness = crate::oracle::fused::top_k_scan::Phase2PositionalGatherHarness::new(
        Arc::clone(store),
        tight_session,
        pf,
        opened,
        Arc::clone(schema),
        &tight_dyn,
    );
    let err = tight_harness
        .fetch_positions(positions, 0)
        .await
        .expect_err("tight pool must refuse positional scratch/payload pre-admission");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tight_harness);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies multi-granule range-key isolation (granule 1 never aliases cached
/// granule 0), reuse of the already-supplied open handle without reopening
/// object storage, and tight-pool scratch pre-admission refusal.
///
/// # Panics
///
/// Panics if range-keyed values mismatch, handle reopens occur, or pool
/// accounting/refusal invariants fail.
async fn g4_assert_multi_granule_range_isolation_and_refusal(
    build_session: &VortexSession,
    schema: &SchemaRef,
) {
    use datafusion::execution::memory_pool::MemoryPool;
    use object_store::memory::InMemory;
    use vortex::session::SessionExt as _;

    const MULTI_ROWS: usize = 10_000;
    const MULTI_PATH: &str = "tenant/g4_multi_granule_dict.vortex";

    let raw_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (meta, eager_canonical) =
        persist_late_gather_dict_file(build_session, &raw_store, MULTI_PATH, 2_048, MULTI_ROWS)
            .await;
    let read_log = Arc::new(ReadLog::default());
    let logged_store: Arc<dyn ObjectStore> = Arc::new(LoggedStore {
        inner: Arc::clone(&raw_store),
        log: Arc::clone(&read_log),
    });

    let session = oracle_vortex_session()
        .fork()
        .with_some(crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession::new());
    let pf = PartitionedFile::from(meta);
    let opened = Arc::new(
        open_session_vortex_file(&session, &logged_store, &pf)
            .await
            .expect("open multi-granule dict file"),
    );
    let file_size = pf.object_meta.size;
    let reads_before_g0 = read_log.ranges(file_size).len();
    assert!(reads_before_g0 > 0, "initial open reads tail");

    let pool = RecordingMemoryPool::new(64 << 20);
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let mut harness = crate::oracle::fused::top_k_scan::Phase2PositionalGatherHarness::new(
        Arc::clone(&logged_store),
        session.clone(),
        pf.clone(),
        Arc::clone(&opened),
        Arc::clone(schema),
        &pool_dyn,
    );

    let g0_pos = [3_u64, 42, 4_095];
    let (g0_batch, _) = harness.fetch_positions(&g0_pos, 0).await.expect("g0 fetch");
    assert_utf8_gather_matches_canonical(&g0_batch, &g0_pos, &eager_canonical, "granule 0");
    let all_reads = read_log.ranges(file_size);
    let reads_after_g0 = &all_reads[reads_before_g0..];
    assert!(
        reads_after_g0.iter().all(|b| b.end < file_size),
        "granule 0 gather must reuse supplied handle without tail reopen: {reads_after_g0:?}"
    );

    let g1_pos = [8_192_u64, 8_200, 9_999];
    let (g1_batch, _) = harness.fetch_positions(&g1_pos, 0).await.expect("g1 fetch");
    assert_utf8_gather_matches_canonical(&g1_batch, &g1_pos, &eager_canonical, "granule 1");
    let lane_session = session
        .get_opt::<crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession>()
        .expect("lane session");
    assert_eq!(lane_session.cached_lane_count(), 2);
    assert!(lane_session.reserved_bytes() > 0);
    lane_session.clear();
    assert_eq!(lane_session.reserved_bytes(), 0);
    drop(g1_batch);
    drop(g0_batch);
    drop(harness);
    assert_eq!(pool.reserved(), 0);

    g4_assert_tight_pool_positional_refusal(&logged_store, pf, opened, schema, &g0_pos).await;
}

/// Verifies sparse-to-dense dictionary gather crossover and held-output
/// stability through production [`crate::oracle::fused::top_k_scan::Phase2GatherContext`]
/// requests over a persisted `Dict(VarBinView)` Vortex file without mutating
/// or aliasing retained Arrow outputs, settling the actual owning
/// [`RecordingMemoryPool`] strictly to zero on drop.
///
/// # Panics
///
/// Panics if sparse gather activation, dense crossover, held-output stability,
/// eager parity, or owning-pool settlement fail.
#[tokio::test]
async fn g4_late_gather_crossover_and_held_output() {
    use arrow::array::StringArray;
    use datafusion::execution::memory_pool::MemoryPool;
    use object_store::memory::InMemory;
    use vortex::session::SessionExt as _;

    const DICT_LEN: usize = 2_048;
    const ROWS: usize = 4_096;
    const FILE_PATH: &str = "tenant/g4_late_gather_dict.vortex";

    let build_session = oracle_vortex_session().fork();
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (meta, eager_canonical) =
        persist_late_gather_dict_file(&build_session, &store, FILE_PATH, DICT_LEN, ROWS).await;
    let schema = Arc::new(Schema::new(vec![Field::new(
        "phrase",
        DataType::Utf8,
        false,
    )]));
    let file_id = ObjectIdentity::from_path(meta.location.as_ref(), meta.e_tag.as_deref());

    // 1. Short dense span (< minimum sample span) remains in Gather mode.
    g4_assert_short_dense_remains_gather(&store, &meta, &schema, file_id).await;

    // 2. Sparse production Phase-2 request remains in Gather mode; hold Arrow
    //    output (owned by `pool`) across automatic crossover.
    let session = oracle_vortex_session()
        .fork()
        .with_some(crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession::new());
    let pf = PartitionedFile::from(meta);
    let opened = Arc::new(
        open_session_vortex_file(&session, &store, &pf)
            .await
            .expect("open late gather dict file"),
    );
    let pool = RecordingMemoryPool::new(64 << 20);
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let mut harness = crate::oracle::fused::top_k_scan::Phase2PositionalGatherHarness::new(
        Arc::clone(&store),
        session.clone(),
        pf,
        opened,
        Arc::clone(&schema),
        &pool_dyn,
    );
    let sparse_positions = [3_u64, 7, 41, 128, 1_024, 2_047, 4_095];
    let (held_sparse_batch, held_sparse_bytes) = harness
        .fetch_positions(&sparse_positions, 0)
        .await
        .expect("sparse production phase2 fetch");
    assert!(
        held_sparse_bytes > 0 && pool.reserved() >= held_sparse_bytes,
        "owning pool must hold decoded sparse output charge"
    );
    let lane_session = session
        .get_opt::<crate::oracle::fused::top_k_scan::Phase2AdaptiveLaneSession>()
        .expect("lane session");
    let after_sparse = lane_session
        .granule_snapshot(file_id, 0, 0)
        .expect("granule 0 after sparse");
    assert_eq!(after_sparse.mode, AdaptiveGranuleMode::Gather);
    assert_eq!(after_sparse.whole_decode_count, 0);
    assert_eq!(after_sparse.touched_frames, 3);
    assert_eq!(
        lane_session
            .adaptive_report(file_id, 0)
            .expect("sparse report")
            .transitions_to_whole,
        0
    );

    // 3. Dense waves on the SAME live Phase-2 gather context trigger automatic
    //    Gather -> WholeGranule crossover strictly once and reuse it.
    g4_assert_dense_waves_crossover(
        &mut harness,
        &lane_session,
        file_id,
        &eager_canonical,
        ROWS,
        held_sparse_bytes,
    )
    .await;

    // 4. Syncing the caller's batch reservation MUST NOT release the adaptive
    //    lane session's independent reservation while lanes remain live.
    harness
        .sync_reserved(held_sparse_bytes)
        .expect("sync held sparse bytes while lanes stay live");
    let live_lane_reserved = lane_session.reserved_bytes();
    assert!(
        live_lane_reserved > 0 && live_lane_reserved == lane_session.retained_bytes(),
        "lane session must hold exact independent reservation while live"
    );
    assert_eq!(
        pool.reserved(),
        held_sparse_bytes.saturating_add(live_lane_reserved),
        "syncing caller reservation must not drop live adaptive lane reservation"
    );

    // 5. Clearing adaptive lanes releases their independent reservation while
    //    keeping held sparse batch + reservation alive and byte-identical.
    lane_session.clear();
    assert_eq!(lane_session.reserved_bytes(), 0);
    assert_eq!(pool.reserved(), held_sparse_bytes);
    let held_col = held_sparse_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("held utf8 col");
    for (idx, &pos) in sparse_positions.iter().enumerate() {
        let expected = eager_canonical.bytes_at(usize::try_from(pos).expect("fits usize"));
        assert_eq!(held_col.value(idx).as_bytes(), expected.as_slice());
    }

    drop(held_sparse_batch);
    drop(harness);
    assert_eq!(pool.reserved(), 0);

    // 6. Multi-granule range-key isolation, open-handle reuse, and OOM refusal.
    g4_assert_multi_granule_range_isolation_and_refusal(&build_session, &schema).await;
}
