/// Two sealed spans files of two zone granules each, planned once so their
/// footers are resident while [`Self::evict`] makes their metadata cold.
struct ColdEvidenceFixture {
    /// Warehouse root.
    dir: tempfile::TempDir,
    /// Logged warehouse and node caches.
    objects: Arc<BifrostIcebergStorage>,
    /// Ranged reads of the warehouse.
    log: Arc<crate::vortex::tests::ReadLog>,
    /// Snapshot publishing both files.
    snapshot: Arc<crate::catalog::CachedPinnedSnapshot>,
    /// Table the files belong to.
    table: iceberg::table::Table,
    /// Tenant both files are sealed for.
    tenant: DataTenantId,
}

impl ColdEvidenceFixture {
    /// Rows in each file: two zone granules, so sizing must read zones.
    const ROWS: i64 = 16_384;

    /// Writes both files with `duration_ms` ascending across them.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be written.
    async fn new() -> Self {
        let tenant = DataTenantId::new_v7();
        let (table, write_schema) = projection_table_and_schema().await;
        let batch = |file: i64| {
            let start = file * Self::ROWS;
            exact_stats_batch(
                &write_schema,
                &(start..start + Self::ROWS).map(Some).collect::<Vec<_>>(),
                &(start..start + Self::ROWS)
                    .map(|row| 1_700_000_000_000_000 + row)
                    .collect::<Vec<_>>(),
            )
        };
        let (dir, objects, log, snapshot) =
            exact_stats_fixture(true, &[(tenant, batch(0)), (tenant, batch(1))]);
        Self {
            dir,
            objects,
            log,
            snapshot,
            table,
            tenant,
        }
    }

    /// A provider as a fresh request builds it.
    ///
    /// # Panics
    ///
    /// Panics if the provider cannot be built.
    async fn provider(&self) -> OracleTableProvider {
        spans_provider(
            self.table.clone(),
            Arc::clone(&self.snapshot),
            Arc::clone(&self.objects),
            self.tenant,
        )
        .await
    }

    /// Node cache charging metadata reads.
    ///
    /// # Panics
    ///
    /// Panics if the fixture storage has no immutable file cache.
    fn file_cache(&self) -> &crate::storage::file_cache::ImmutableFileCache {
        self.objects
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache")
    }

    /// Drops every cached segment, keeping the opened files.
    ///
    /// # Panics
    ///
    /// Panics if the fixture storage has no range cache.
    fn evict(&self) {
        self.objects
            .storage()
            .data_cache()
            .expect("range cache")
            .clear();
    }

    /// Byte ranges of `column`'s NDV registers in both files, in order, empty
    /// when the writer kept none.
    ///
    /// # Panics
    ///
    /// Panics if a file cannot be opened or carries malformed registers.
    fn registers(&self, column: &str) -> Vec<std::ops::Range<u64>> {
        use bifrost_storage::vortex::ndv::{WyrdNdvLayoutState, try_find_column_ndv_data};

        let mut ranges: Vec<_> = (0..2)
            .filter_map(|part| {
                let path = self.dir.path().join(format!("tenant/spans/part-{part}.vortex"));
                let file = crate::vortex::tests::open(std::fs::read(path).expect("part"));
                let state =
                    try_find_column_ndv_data(file.footer(), column).expect("ndv layout")?;
                let WyrdNdvLayoutState::Valid(ndv) = state else {
                    panic!("{column} carries malformed registers");
                };
                let segment = usize::try_from(*ndv.segment()).expect("segment");
                let spec = file.footer().segment_map()[segment];
                Some(spec.offset..spec.offset + u64::from(spec.length))
            })
            .collect();
        ranges.sort_by_key(|range| (range.start, range.end));
        ranges
    }

    /// Verifies grouped-distinct planning from completely empty caches (zero
    /// prewarm) reads only the file footers and its key columns' NDV registers,
    /// then repeats warm with zero storage reads.
    ///
    /// # Panics
    ///
    /// Panics if cold planning falls back, reads unrelated optional metadata,
    /// or the immediate warm repeat issues any storage read.
    async fn assert_empty_cache_grouped_distinct(&self, sql: &str) {
        let mut expected_ndv: Vec<_> = ["duration_ms", "event_time"]
            .into_iter()
            .flat_map(|col| self.registers(col))
            .collect();
        expected_ndv.sort_by_key(|range| (range.start, range.end));

        let part_bounds: Vec<(u64, u64)> = (0..2)
            .map(|part| {
                let path = self
                    .dir
                    .path()
                    .join(format!("tenant/spans/part-{part}.vortex"));
                let bytes = std::fs::read(&path).expect("part bytes");
                let file_len = bytes.len() as u64;
                let file = crate::vortex::tests::open(bytes);
                let max_seg_end = file
                    .footer()
                    .segment_map()
                    .iter()
                    .map(|s| s.offset + u64::from(s.length))
                    .max()
                    .unwrap_or(0);
                (file_len, max_seg_end)
            })
            .collect();

        let cold_before = self.reads();
        assert!(
            !self.plan(sql).await,
            "empty-cache grouped-distinct planning must acquire complete reusable evidence"
        );
        let cold_after_io = self.io_counts();
        let mut non_footer_reads = Vec::new();
        for read in self.log.ranges(u64::MAX).split_off(cold_before) {
            let is_strict_footer_read = part_bounds.iter().any(|&(file_len, max_seg_end)| {
                read.start >= max_seg_end && read.end <= file_len
            });
            if !is_strict_footer_read {
                non_footer_reads.push(read);
            }
        }
        non_footer_reads.sort_by_key(|range| (range.start, range.end));
        assert_eq!(
            non_footer_reads, expected_ndv,
            "empty-cache grouped-distinct must read only its key columns' NDV registers outside footer reads"
        );
        assert!(
            !self.plan(sql).await,
            "immediate warm grouped-distinct repeat must remain complete"
        );
        assert_eq!(
            self.io_counts(),
            cold_after_io,
            "immediate warm grouped-distinct repeat must issue zero ranged, HEAD, or unbounded GET reads"
        );
    }

    /// Reads the store has served.
    fn reads(&self) -> usize {
        self.log.ranges(u64::MAX).len()
    }

    /// Total `(ranged_reads, head_requests, unbounded_gets)` served by the
    /// logged store so warm assertions catch `HEAD` and unbounded `GET` I/O as
    /// well as ranged reads.
    fn io_counts(&self) -> (usize, usize, usize) {
        (
            self.reads(),
            self.log.head_count(),
            self.log.unbounded_get_count(),
        )
    }

    /// Sizes `duration_ms >= 24576`, which leaves the last granule of the last
    /// file, on a fresh request.
    ///
    /// # Panics
    ///
    /// Panics if the snapshot cannot be planned.
    async fn size(&self) -> (crate::scan_sizing::ScanSize, bool) {
        use datafusion::logical_expr::{col, lit};

        let provider = self.provider().await;
        let filters = vec![col("duration_ms").gt_eq(lit(24_576_i64))];
        let scope = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: filters.clone(),
        };
        let size = provider
            .scan_size(&fixture_session().state(), &filters, &scope)
            .await
            .expect("sizing plans");
        (size, provider.had_cold_sizing())
    }

    /// Plans `sql` over `spans` and `peers`, two tables of the same files,
    /// through the production logical and physical planner, returning whether
    /// the plan was built on incomplete evidence.
    ///
    /// # Panics
    ///
    /// Panics if planning fails.
    async fn plan(&self, sql: &str) -> bool {
        let session = fixture_session();
        let mut providers = Vec::new();
        for table in ["spans", "peers"] {
            let provider = Arc::new(self.provider().await);
            session
                .register_table(table, Arc::clone(&provider) as _)
                .expect("register table");
            providers.push(provider);
        }
        let statement = datafusion::sql::parser::DFParser::parse_sql(sql)
            .expect("parse sql")
            .pop_front()
            .expect("statement");
        let logical = crate::oracle::Oracle::plan_logical(
            &session,
            &exact_stats_context(self.tenant),
            &statement,
            &[],
            None,
        )
        .await
        .expect("logical plan");
        crate::oracle::Oracle::plan_physical(&session, &logical)
            .await
            .expect("physical plan");
        providers.iter().any(|provider| provider.had_cold_sizing())
    }
}

/// A cold request that acquires its predicate evidence sizes exactly like a
/// warm one and leaves its plan reusable; a refused or failed acquisition
/// keeps the plan ineligible.
///
/// # Panics
///
/// Panics if a complete sizing is reported cold, an incomplete one is not, or
/// a warm request reads the store.
#[tokio::test]
async fn completed_cold_sizing_is_reusable_and_incomplete_sizing_is_not() {
    let fixture = ColdEvidenceFixture::new().await;
    let (first, cold) = fixture.size().await;
    assert!(!cold, "the first request opens, acquires, and completes");

    fixture.evict();
    let before = fixture.reads();
    assert_eq!(fixture.size().await, (first, false));
    let acquired = fixture.reads();
    assert!(acquired > before, "evicted zones are acquired from the store");
    assert_eq!(fixture.size().await, (first, false));
    assert_eq!(fixture.reads(), acquired, "a warm request reads nothing");

    fixture.evict();
    fixture.file_cache().set_prepared_indexes_cap_for_test(Some(1));
    let (refused, cold) = fixture.size().await;
    assert!(cold, "a refused acquisition is incomplete");
    assert!(refused.bytes > first.bytes, "unknown zones keep every row");
    assert_eq!(fixture.reads(), acquired, "a refusal reads nothing");
    fixture.file_cache().set_prepared_indexes_cap_for_test(None);

    let part = fixture.dir.path().join("tenant/spans/part-1.vortex");
    let bytes = std::fs::read(&part).expect("part");
    std::fs::remove_file(&part).expect("remove part");
    assert!(fixture.size().await.1, "a failed read is incomplete");
    std::fs::write(&part, bytes).expect("restore part");
    assert_eq!(fixture.size().await, (first, false));
}

/// Planning reads NDV registers for a query's cardinality keys alone, however
/// many other columns it projects, and a plan costed without registers it asked
/// for is not reusable.
///
/// # Panics
///
/// Panics if a query reads anything but its keys' registers, or refused
/// registers leave the plan reusable.
#[tokio::test]
async fn planning_acquires_only_key_ndv_and_reports_refusal() {
    let fixture = ColdEvidenceFixture::new().await;
    for column in ["duration_ms", "event_time"] {
        assert_eq!(fixture.registers(column).len(), 2, "{column} has registers");
    }
    let grouped = "SELECT duration_ms, MAX(event_time), MIN(unused_payload) FROM spans \
                   GROUP BY duration_ms";
    let grouped_distinct = "SELECT event_time, COUNT(DISTINCT duration_ms), MIN(unused_payload) \
                            FROM spans GROUP BY event_time";
    let cases: [(&str, &[&str]); 9] = [
        ("SELECT MIN(duration_ms), MAX(event_time) FROM spans", &[]),
        (
            "SELECT duration_ms, event_time FROM spans ORDER BY duration_ms",
            &[],
        ),
        (grouped, &["duration_ms"]),
        (
            "SELECT COUNT(DISTINCT duration_ms), MAX(event_time) FROM spans",
            &["duration_ms"],
        ),
        (grouped_distinct, &["duration_ms", "event_time"]),
        (
            "SELECT DISTINCT d FROM (SELECT duration_ms AS d, event_time FROM spans)",
            &["duration_ms"],
        ),
        (
            "SELECT s.duration_ms, s.event_time, p.event_time, p.unused_payload \
             FROM spans s JOIN peers p ON s.duration_ms = p.duration_ms",
            &["duration_ms"],
        ),
        (
            "SELECT s.duration_ms, p.duration_ms, p.unused_payload \
             FROM spans s JOIN peers p ON s.event_time = p.event_time",
            &["event_time"],
        ),
        (
            "SELECT event_time, unused_payload, \
             ROW_NUMBER() OVER (PARTITION BY duration_ms ORDER BY event_time) FROM spans",
            &["duration_ms"],
        ),
    ];

    // Measure grouped-distinct from completely empty caches (zero prewarm)
    // through an immediate warm repeat before running the evicted-metadata matrix.
    fixture
        .assert_empty_cache_grouped_distinct(grouped_distinct)
        .await;

    for (sql, keys) in cases {
        fixture.evict();
        let before = fixture.reads();
        assert!(!fixture.plan(sql).await, "{sql}: evidence is complete");
        let after_io = fixture.io_counts();
        let mut read = fixture.log.ranges(u64::MAX).split_off(before);
        read.sort_by_key(|range| (range.start, range.end));
        let mut expected: Vec<_> = keys.iter().flat_map(|key| fixture.registers(key)).collect();
        expected.sort_by_key(|range| (range.start, range.end));
        assert_eq!(read, expected, "{sql}: reads its keys' registers alone");
        assert!(
            !fixture.plan(sql).await,
            "{sql}: warm repeat stays complete"
        );
        assert_eq!(
            fixture.io_counts(),
            after_io,
            "{sql}: warm repeat issues zero ranged, HEAD, or unbounded GET reads"
        );
    }

    fixture.evict();
    fixture.file_cache().set_prepared_indexes_cap_for_test(Some(1));
    assert!(
        fixture.plan(grouped).await,
        "a plan costed without its registers is not reusable"
    );
}
