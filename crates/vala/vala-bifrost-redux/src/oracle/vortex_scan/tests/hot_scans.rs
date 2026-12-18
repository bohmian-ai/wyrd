/// The ranged reads and `HEAD` requests a logged store served, in order.
#[derive(Debug, Default)]
pub(crate) struct ReadLog {
    ranges: Mutex<Vec<object_store::GetRange>>,
    heads: std::sync::atomic::AtomicUsize,
    /// While set, every ranged read parks until [`Self::release_reads`].
    held: std::sync::atomic::AtomicBool,
    /// Ranged reads parked on `held` right now; a dropped read unparks.
    parked: std::sync::atomic::AtomicUsize,
    /// Wakes parked reads on release.
    released: tokio::sync::Notify,
    /// Wakes [`Self::read_parked`] whenever a read parks.
    parked_changed: tokio::sync::Notify,
}

impl ReadLog {
    /// The byte ranges read so far from an object of `len` bytes.
    ///
    /// # Panics
    /// Panics when a logged range does not fit the object.
    pub(crate) fn ranges(&self, len: u64) -> Vec<Range<u64>> {
        self.ranges
            .lock()
            .expect("read log")
            .iter()
            .map(|range| range.as_range(len).expect("a logged range fits"))
            .collect()
    }

    /// Number of `HEAD` requests served so far.
    pub(crate) fn head_count(&self) -> usize {
        self.heads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Parks every later ranged read until [`Self::release_reads`].
    pub(crate) fn hold_reads(&self) {
        self.held.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Releases every parked and later ranged read.
    pub(crate) fn release_reads(&self) {
        self.held.store(false, std::sync::atomic::Ordering::SeqCst);
        self.released.notify_waiters();
    }

    /// Ranged reads parked right now.
    pub(crate) fn parked_reads(&self) -> usize {
        self.parked.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolves once at least one ranged read is parked.
    pub(crate) async fn read_parked(&self) {
        loop {
            let changed = self.parked_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.parked_reads() > 0 {
                return;
            }
            changed.await;
        }
    }

    /// Parks the calling read while reads are held, counting it in `parked`
    /// until it is released or dropped.
    async fn gate(&self) {
        /// Uncounts a parked read however it ends.
        struct Parked<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for Parked<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        if !self.held.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.parked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _parked = Parked(&self.parked);
        self.parked_changed.notify_waiters();
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !self.held.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            released.await;
        }
    }

    /// Logs `range`.
    fn push(&self, range: object_store::GetRange) {
        self.ranges.lock().expect("read log").push(range);
    }

    /// Logs one `HEAD` request.
    fn push_head(&self) {
        self.heads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A store that logs every ranged read before delegating it.
#[derive(Debug)]
pub(crate) struct LoggedStore {
    /// The store every call delegates to.
    pub(crate) inner: Arc<dyn ObjectStore>,
    /// Where ranged reads are logged.
    pub(crate) log: Arc<ReadLog>,
}

impl fmt::Display for LoggedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LoggedStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for LoggedStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        if options.head {
            self.log.push_head();
        }
        if let Some(range) = &options.range {
            self.log.push(range.clone());
            self.log.gate().await;
        }
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        for range in ranges {
            self.log.push(range.clone().into());
        }
        self.log.gate().await;
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> object_store::Result<()> {
        self.inner.rename_opts(from, to, options).await
    }
}

/// The fixture warehouse under `root`, its store logging ranged reads to
/// `log`.
///
/// # Panics
/// Panics when the fixture storage is shared.
pub(in crate::oracle) fn logged_warehouse(
    root: &std::path::Path,
    log: &Arc<ReadLog>,
) -> Arc<BifrostIcebergStorage> {
    let Ok(storage) = Arc::try_unwrap(BifrostStorage::for_test(root, true)) else {
        panic!("a fresh fixture storage is unshared");
    };
    let log = Arc::clone(log);
    let storage = storage.with_objects_for_test(|inner| Arc::new(LoggedStore { inner, log }));
    Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", root.display()),
    ))
}

/// The fixture rows as a sealed Vortex object for the fixture tenant.
fn vortex_fixture(shredded: bool) -> Bytes {
    Bytes::from(write_sealed(&fixture_batch(shredded), &[], *FIXTURE_TENANT))
}

/// The byte ranges of every segment under the layout at `path` in
/// `bytes`'s footer, each name a child of the layout before it, past
/// any wrapping layout.
///
/// # Panics
/// Panics when a name is not a child on the path.
pub(crate) fn segment_ranges(bytes: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
    let file = open(bytes.to_vec());
    let mut node: LayoutRef = Arc::clone(file.footer().layout());
    for name in path {
        let parent = node;
        node = parent
            .depth_first_traversal()
            .map(|layout| layout.expect("layout"))
            .find_map(|layout| {
                layout
                    .child_names()
                    .zip(layout.children().expect("children"))
                    .find_map(|(child, layout)| (child.as_ref() == *name).then_some(layout))
            })
            .unwrap_or_else(|| panic!("no child {name} on {path:?}"));
    }
    let segments = file.footer().segment_map();
    node.depth_first_traversal()
        .flat_map(|layout| layout.expect("layout").segment_ids())
        .map(|id| {
            let spec = &segments[*id as usize];
            spec.offset..spec.offset + u64::from(spec.length)
        })
        .collect()
}

/// Whether any of `reads` overlaps any of `segments`.
pub(crate) fn overlaps(reads: &[Range<u64>], segments: &[Range<u64>]) -> bool {
    reads.iter().any(|read| {
        segments
            .iter()
            .any(|segment| read.start < segment.end && segment.start < read.end)
    })
}

/// A Vortex hot leaf returns exactly what the Parquet hot leaf returns for
/// the same rows, shredded or not: struct fields and a null struct,
/// Variant keys across shredded, residual, mistyped and absent values,
/// whole Variants, span-shaped lists of Variants, and a pushed Variant
/// predicate.
#[tokio::test]
async fn vortex_hot_scan_reads_exactly_what_parquet_reads() {
    for shredded in [true, false] {
        let parquet = HotTable::new(&write_file(shredded), logical_schema());
        let vortex = HotTable::new_vortex(&vortex_fixture(shredded), logical_schema());
        for sql in [
            "SELECT s['a'] AS s_a, s['b'] AS s_b, v ->> 'a' AS v_a, v ->> 'b' AS v_b, \
             v ->> 'c' AS v_c FROM t ORDER BY id",
            "SELECT id, s FROM t ORDER BY id",
            "SELECT id FROM t WHERE v ->> 'a' = '2' ORDER BY id",
        ] {
            let expected = parquet.sql(sql).await;
            let read = vortex.sql(sql).await;
            assert_eq!(
                read.columns(),
                expected.columns(),
                "{sql}, shredded {shredded}"
            );
        }
        assert_eq!(
            json_rows(
                vortex
                    .sql("SELECT v FROM t ORDER BY id")
                    .await
                    .column(0)
                    .as_ref()
            ),
            [
                json!({"a": 1, "b": "x"}),
                json!({"a": 2, "c": true}),
                json!({"a": "str"}),
                Value::Null,
            ],
            "shredded {shredded}"
        );
        let events = "SELECT id, events FROM t ORDER BY id";
        let (read, expected) = (vortex.sql(events).await, parquet.sql(events).await);
        assert_eq!(read.num_rows(), expected.num_rows());
        let attributes = |batch: &RecordBatch| {
            let lists = batch.column(1).as_list::<i32>();
            (0..lists.len())
                .map(|row| {
                    (!lists.is_null(row)).then(|| {
                        let element = lists.value(row);
                        let element = element.as_struct();
                        (
                            texts(
                                &RecordBatch::from(element.clone())
                                    .project(&[0])
                                    .expect("name"),
                            ),
                            json_rows(element.column(1).as_ref()),
                        )
                    })
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            attributes(&read),
            attributes(&expected),
            "shredded {shredded}"
        );
    }
}

/// The bytes an open reads before it knows the file's layout: the
/// footer read covers at most this many bytes at the object's tail.
const FOOTER_WINDOW: u64 = 1 << 16;

/// The ranges of the segments under `path` in `file` that lie wholly
/// before its footer window, so only a payload read can fetch them.
pub(crate) fn payload_ranges(file: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
    let window = file.len() as u64 - FOOTER_WINDOW;
    segment_ranges(file, path)
        .into_iter()
        .filter(|range| range.end <= window)
        .collect()
}

/// Reading one shredded Variant key fetches that key's typed leaf and
/// never the bytes of its shredded sibling.
#[tokio::test]
async fn vortex_variant_key_read_skips_its_shredded_sibling() {
    let rows = 50_000_i64;
    let documents = (0..rows)
        .map(|row| {
            format!(
                r#"{{"a":{row},"b":"{}"}}"#,
                hex::encode(blake3::hash(&row.to_le_bytes()).as_bytes())
            )
        })
        .collect::<Vec<_>>();
    let documents = documents
        .iter()
        .map(|doc| Some(doc.as_str()))
        .collect::<Vec<_>>();
    let variant = variant_of(
        &documents,
        Some([("a", DataType::Int64), ("b", DataType::Utf8)]),
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        variant_field("v", true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("v", variant.data_type().clone(), true)
                .with_metadata(variant_field("v", true).metadata().clone()),
        ])),
        vec![Arc::new(Int64Array::from_iter_values(0..rows)), variant],
    )
    .expect("batch");
    let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let own = payload_ranges(&file, &["v", "typed_value", "a"]);
    let sibling = payload_ranges(&file, &["v", "typed_value", "b"]);
    assert!(
        !own.is_empty() && !sibling.is_empty(),
        "both leaves precede the footer"
    );

    let table = HotTable::new_vortex(&file, schema);
    let read = table.sql("SELECT v ->> 'a' FROM t WHERE id = 49999").await;
    assert_eq!(texts(&read), [vec![Some("49999".to_owned())]]);
    let reads = table.reads().ranges(file.len() as u64);
    assert!(overlaps(&reads, &own), "the key's own leaf is read");
    assert!(
        !overlaps(&reads, &sibling),
        "the sibling leaf is not read: {reads:?}, sibling {sibling:?}"
    );
}

/// A file too large for the opening footer read: `rows` ids and names.
pub(in crate::oracle) fn large_batch(rows: i64) -> RecordBatch {
    let id = |field: Field, id: &str| {
        field.with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_owned(),
        )]))
    };
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            id(Field::new("id", DataType::Int64, false), "1"),
            id(Field::new("name", DataType::Utf8, false), "2"),
        ])),
        vec![
            Arc::new(Int64Array::from_iter_values(0..rows)),
            Arc::new(StringArray::from_iter_values((0..rows).map(|row| {
                hex::encode(blake3::hash(&row.to_le_bytes()).as_bytes())
            }))),
        ],
    )
    .expect("batch")
}

/// A repeated hot scan of a warehouse object is served from the node's
/// byte cache: the second query returns the same rows and reads no data
/// segment from the store.
#[tokio::test]
async fn vortex_repeated_hot_scan_reads_segments_from_the_byte_cache() {
    let batch = large_batch(20_000);
    let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let len = file.len() as u64;
    let table = HotTable::new_vortex(&file, batch.schema());
    let sql = "SELECT name FROM t WHERE id >= 19990 ORDER BY id";
    let first = table.sql(sql).await;
    assert_eq!(first.num_rows(), 10);
    let stored = table.reads().ranges(len).len();
    assert!(stored > 0, "the first scan reads the store");
    assert_eq!(table.sql(sql).await, first);
    assert_eq!(
        table.reads().ranges(len).len(),
        stored,
        "the repeated scan is served from the cache: {:?} of {len}",
        table.reads().ranges(len)
    );
}

/// A warehouse object that vanished after its footer and one column's
/// segments were cached fails as stale via [`StaleMarkingReads`] when a
/// subsequent scan fetches an uncached segment (Scenario 3.2).
///
/// # Panics
/// Panics when the second scan yields rows or fails without the stale marker.
#[tokio::test]
async fn vanished_vortex_object_fails_as_stale_on_uncached_segment() {
    let batch = large_batch(20_000);
    let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let table = HotTable::new_vortex(&file, batch.schema());
    // Warm footer + `id` column segment; `name` remains uncached.
    assert_eq!(table.sql("SELECT id FROM t").await.num_rows(), 20_000);
    table.remove_vortex_object();
    // Querying the uncached `name` column must fail as stale via StaleMarkingReads.
    let plan = table.plan("SELECT name FROM t").await;
    let error = datafusion::physical_plan::collect(plan, table.context().task_ctx())
        .await
        .expect_err("a vanished object with an uncached segment must fail as stale");
    assert!(
        super::super::exec::is_stale_iceberg_object_error(&error),
        "{error}"
    );
}

/// Warm footer-cache hits on snapshot-pinned immutable warehouse objects
/// issue zero `store.head()` calls (Scenario 3.1).
#[tokio::test]
async fn warm_footer_cache_issues_zero_head_calls() {
    let batch = large_batch(20_000);
    let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let table = HotTable::new_vortex(&file, batch.schema());
    let sql = "SELECT name FROM t WHERE id >= 19990 ORDER BY id";
    assert_eq!(table.sql(sql).await.num_rows(), 10);
    let heads_after_first = table.reads().head_count();
    assert_eq!(table.sql(sql).await.num_rows(), 10);
    assert_eq!(
        table.reads().head_count(),
        heads_after_first,
        "warm footer-cache hits must issue zero store.head() calls"
    );
}

/// Cross-query [`OpenedVortexFileCache`] reuses the validated `VortexFile`
/// and `LayoutReader` for the same `(path, tenant)` and rejects a wrong
/// tenant against the same cached path with `QueryTenantInvariant`
/// (Scenario 3.2).
#[tokio::test]
async fn opened_vortex_file_cache_reuses_entry_and_isolates_tenants() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let batch = large_batch(2_000);
    let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let size = bytes.len() as u64;
    let path = Path::from("tenant/cache_test.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, bytes.into())
        .await
        .expect("put vortex file");

    let store = warehouse.storage().objects();
    let meta_cache = warehouse
        .storage()
        .metadata_cache()
        .expect("metadata cache");
    let data_cache = warehouse.storage().data_cache();
    let resources = warehouse.storage().metadata_resources();

    let first = open_cached_vortex_file(
        store,
        meta_cache,
        data_cache,
        resources,
        *FIXTURE_TENANT,
        path.to_string(),
        size,
    )
    .await
    .expect("first open");
    let second = open_cached_vortex_file(
        store,
        meta_cache,
        data_cache,
        resources,
        *FIXTURE_TENANT,
        path.to_string(),
        size,
    )
    .await
    .expect("second open hits cross-query cache");
    assert!(
        Arc::ptr_eq(&first, &second),
        "second open must reuse the exact cached CachedOpenedVortexFile"
    );

    let wrong_tenant = DataTenantId::new_v7();
    let err = open_cached_vortex_file(
        store,
        meta_cache,
        data_cache,
        resources,
        wrong_tenant,
        path.to_string(),
        size,
    )
    .await
    .expect_err("wrong tenant against cached path must fail");
    assert!(
        is_tenant_invariant_error(&err),
        "expected QueryTenantInvariant, got: {err}"
    );
}

/// A cached segment lookup that Vortex polled once and then left waiting
/// does not keep a lookup the scan demands from finishing: a lookup reads
/// no store, so each is answered on its first poll.
///
/// # Panics
/// Panics when a lookup is not answered on its first poll, or the
/// demanded lookup does not return its cached segment within the
/// deadline.
#[tokio::test]
async fn cached_segment_lookups_finish_beside_unpolled_lookups() {
    use futures_util::FutureExt as _;

    let path = Path::from("object.vortex");
    let cache = Arc::new(RangeCache::new(
        1 << 20,
        crate::resources::OracleResources::for_test().metadata(),
    ));
    for id in 0..8 {
        cache.put_segment(&path, id, &[1; 8], 8);
    }
    let segments = CachedSegments {
        cache: Some(cache),
        immutable_file_cache: None,
        tenant: None,
        object: ObjectIdentity::from_path(path.as_ref(), None),
        path: Arc::from(path.as_ref()),
        cache_writes: true,
    };
    let mut waiting: Vec<_> = (0..7).map(|id| segments.get(SegmentId::from(id))).collect();
    for lookup in &mut waiting {
        assert!(
            lookup.now_or_never().is_some(),
            "a cached lookup is answered on its first poll"
        );
    }
    let demanded = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        segments.get(SegmentId::from(7)),
    )
    .await
    .expect("the demanded lookup finishes")
    .expect("the object exists");
    assert_eq!(demanded.as_deref(), Some(&[1_u8; 8][..]));
}

/// `trace_id = <16-byte literal>` over a `FixedSizeBinary(16)` Bloom
/// column runs natively in the Vortex scan, keeps exactly its row, and
/// for an absent value reads no data segment: every Bloom zone rules it
/// out.
#[tokio::test]
async fn vortex_trace_id_equality_is_native_and_bloom_pruned() {
    let id = |field: Field, id: &str| {
        field.with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_owned(),
        )]))
    };
    let rows = 4 * 8192_u32;
    let trace = |row: u32| {
        let mut trace = [0_u8; 16];
        trace.copy_from_slice(&blake3::hash(&row.to_le_bytes()).as_bytes()[..16]);
        trace
    };
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            id(
                Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                "1",
            ),
            id(Field::new("name", DataType::Utf8, false), "2"),
        ])),
        vec![
            Arc::new(
                arrow::array::FixedSizeBinaryArray::try_from_iter((0..rows).map(trace))
                    .expect("trace ids"),
            ),
            Arc::new(StringArray::from_iter_values(
                (0..rows).map(|row| format!("span-{row}")),
            )),
        ],
    )
    .expect("batch");
    let file = Bytes::from(write_sealed(&batch, &["trace_id"], *FIXTURE_TENANT));
    let len = file.len() as u64;
    let table = HotTable::new_vortex(&file, batch.schema());
    let query = |trace: [u8; 16]| {
        format!(
            "SELECT name FROM t WHERE trace_id = X'{}'",
            hex::encode(trace)
        )
    };

    let plan = table.plan(&query(trace(20_000))).await;
    let names = table.run(Arc::clone(&plan)).await;
    assert_eq!(
        names
            .iter()
            .flat_map(|batch| batch.column(0).as_string::<i32>().iter())
            .collect::<Vec<_>>(),
        [Some("span-20000")]
    );
    assert!(
        crate::vortex::tests::filter_in_vortex_scan(plan.as_ref()),
        "the equality runs natively in the Vortex scan: {plan:?}"
    );

    let before = table.reads().ranges(len).len();
    let plan = table.plan(&query([0xAB; 16])).await;
    assert!(
        table
            .run(Arc::clone(&plan))
            .await
            .iter()
            .all(|batch| batch.num_rows() == 0)
    );
    let data = [
        segment_ranges(&file, &["trace_id"]),
        segment_ranges(&file, &["name"]),
    ]
    .concat()
    .into_iter()
    .filter(|range| range.end <= len - FOOTER_WINDOW)
    .collect::<Vec<_>>();
    let reads = table.reads().ranges(len).split_off(before);
    assert!(!data.is_empty(), "the data segments precede the footer");
    assert!(
        !overlaps(&reads, &data),
        "an absent trace reads no data segment: {reads:?}"
    );
}

/// An object with a foreign or missing tenant, or no schema segment, is
/// refused when it is opened: the scan fails with the tenant invariant
/// for a tenant failure and the seal refusal otherwise, emits no rows,
/// and reads only the object's tail, while a sealed object reads its
/// payload.
#[tokio::test]
async fn vortex_hot_scan_refuses_unproven_objects_before_their_payload() {
    let batch = large_batch(100_000);
    let schema = batch.schema();
    let no_schema = vec![
        (
            KEY_TENANT,
            vortex::buffer::ByteBuffer::copy_from(FIXTURE_TENANT.to_string().as_bytes()),
        ),
        (
            crate::vortex::KEY_IDENTITY,
            vortex::buffer::ByteBuffer::copy_from(b"{}"),
        ),
    ];
    for (file, tenant_refusal) in [
        (write_sealed(&batch, &[], DataTenantId::new_v7()), true),
        (write_with_segments(&batch, Vec::new()), true),
        (write_with_segments(&batch, no_schema), false),
    ] {
        let len = file.len() as u64;
        assert!(
            len > 4 * FOOTER_WINDOW,
            "the payload lies before the footer window"
        );
        let table = HotTable::new_vortex(&Bytes::from(file), Arc::clone(&schema));
        let plan = table.plan("SELECT name FROM t").await;
        let error = datafusion::physical_plan::collect(plan, table.context().task_ctx())
            .await
            .expect_err("an unproven object is refused");
        assert_eq!(is_tenant_invariant_error(&error), tenant_refusal, "{error}");
        let reads = table.reads().ranges(len);
        assert!(
            reads.iter().all(|read| read.start >= len - FOOTER_WINDOW),
            "a refused object is read only in its footer window: {reads:?}"
        );
    }

    let file = write_sealed(&batch, &[], *FIXTURE_TENANT);
    let len = file.len() as u64;
    let table = HotTable::new_vortex(&Bytes::from(file), schema);
    assert_eq!(table.sql("SELECT name FROM t").await.num_rows(), 100_000);
    assert!(
        table
            .reads()
            .ranges(len)
            .iter()
            .any(|read| read.start < len - FOOTER_WINDOW),
        "a sealed object reads its payload"
    );
}

/// A table that renamed a column and added a nullable one reads a Vortex
/// object by field ID exactly as it reads the Parquet object: the renamed
/// column keeps its values and the added one reads null.
#[tokio::test]
async fn vortex_hot_scan_resolves_renames_and_additions_by_field_id() {
    let with_id = |field: &Field, name: &str, id: &str| {
        Field::new(name, field.data_type().clone(), field.is_nullable()).with_metadata(
            HashMap::from([(PARQUET_FIELD_ID.to_owned(), id.to_owned())]),
        )
    };
    let logical = logical_schema();
    let evolved = Arc::new(Schema::new(vec![
        with_id(logical.field(0), "ident", "1"),
        with_id(&Field::new("added", DataType::Utf8, true), "added", "99"),
    ]));
    let sql = "SELECT ident, added FROM t ORDER BY ident";
    let read = HotTable::new_vortex(&vortex_fixture(true), Arc::clone(&evolved))
        .sql(sql)
        .await;
    let expected = HotTable::new(&write_file(true), evolved).sql(sql).await;
    assert_eq!(read.columns(), expected.columns());
    assert_eq!(
        read.column(0).as_primitive::<Int64Type>().values().to_vec(),
        [1, 2, 3, 4]
    );
    assert_eq!(read.column(1).null_count(), 4);
}

/// A span-shaped `FixedSizeBinary` Bloom column is written as a
/// `wyrd.bloom.v1` filter recorded in the seal with its field ID and the
/// shared FPP, reads back at its declared width, and an equality
/// predicate on it keeps exactly its row for every inserted value.
#[tokio::test]
async fn vortex_bloom_column_keeps_every_inserted_value() {
    let id = |field: Field, id: &str| {
        field.with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_owned(),
        )]))
    };
    let traces = 1_u8..=40;
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            id(
                Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                "1",
            ),
            id(Field::new("name", DataType::Utf8, false), "2"),
        ])),
        vec![
            Arc::new(
                arrow::array::FixedSizeBinaryArray::try_from_iter(
                    traces.clone().map(|trace| [trace; 16]),
                )
                .expect("trace ids"),
            ),
            Arc::new(StringArray::from_iter_values(
                traces.clone().map(|trace| format!("span-{trace}")),
            )),
        ],
    )
    .expect("batch");
    let file = write_sealed(&batch, &["trace_id"], *FIXTURE_TENANT);
    assert_eq!(
        Vec::from_iter(crate::vortex::evidence::bloom_columns(
            open(file.clone()).footer()
        )),
        ["trace_id"]
    );
    let table = HotTable::new_vortex(&Bytes::from(file), batch.schema());
    assert_eq!(
        table
            .sql("SELECT trace_id FROM t ORDER BY name")
            .await
            .column(0)
            .data_type(),
        &DataType::FixedSizeBinary(16)
    );
    for trace in traces {
        let names = table
            .sql(&format!(
                "SELECT name FROM t WHERE trace_id = X'{}'",
                hex::encode([trace; 16])
            ))
            .await;
        assert_eq!(texts(&names), [vec![Some(format!("span-{trace}"))]]);
    }
}

/// A bulk scan with `cache_writes = false` must still read hot segments
/// from [`RangeCache`] while refusing to insert new segments or evict hot
/// entries.
#[tokio::test]
async fn cached_segments_scan_resistance_preserves_hot_segments() {
    let cache = Arc::new(RangeCache::new(
        1_024,
        crate::resources::OracleResources::for_test().metadata(),
    ));
    let path = Path::from("tenant/spans/hot.vortex");
    let hot_writer = CachedSegments {
        cache: Some(Arc::clone(&cache)),
        immutable_file_cache: None,
        tenant: None,
        object: ObjectIdentity::from_path(path.as_ref(), None),
        path: Arc::from(path.as_ref()),
        cache_writes: true,
    };
    hot_writer
        .put(SegmentId::from(1), ByteBuffer::copy_from(vec![7_u8; 512]))
        .await
        .expect("hot segment put");

    let bulk_reader = CachedSegments {
        cache: Some(Arc::clone(&cache)),
        immutable_file_cache: None,
        tenant: None,
        object: ObjectIdentity::from_path(path.as_ref(), None),
        path: Arc::from(path.as_ref()),
        cache_writes: false,
    };
    // Bulk scan still benefits from hot cached segment 1.
    let hit = bulk_reader
        .get(SegmentId::from(1))
        .await
        .expect("hot get")
        .expect("hot segment must hit");
    assert_eq!(hit.as_slice(), &[7_u8; 512]);

    // Bulk scan writes many segments exceeding cache limit; none are admitted.
    for seg in 2..10_u32 {
        bulk_reader
            .put(SegmentId::from(seg), ByteBuffer::copy_from(vec![9_u8; 512]))
            .await
            .expect("bulk put");
    }
    assert!(
        cache.peek_segment(&path, 2).is_none(),
        "bulk scan with cache_writes=false must not insert into RangeCache"
    );
    assert!(
        cache.peek_segment(&path, 1).is_some(),
        "bulk scan with cache_writes=false must not evict hot segments"
    );
}

/// Verifies that `plan` contains at least one [`VortexSource`] with
/// `scan_v2 = true` and that `VortexPhysicalCodec` preserves `scan_v2 = true`
/// across a protobuf round-trip.
///
/// # Panics
///
/// Panics if no [`VortexSource`] is found, `scan_v2` is false, or codec
/// round-trip fails or drops `scan_v2`.
fn assert_vortex_source_scan_v2_codec_roundtrip(
    plan: &Arc<dyn ExecutionPlan>,
    task_ctx: &Arc<datafusion::execution::TaskContext>,
) {
    let mut found_vortex = false;
    let codec = vortex_stage_codec();
    datafusion::common::tree_node::TreeNode::apply(plan, |node| {
        if let Some(exec) = (node.as_ref() as &dyn std::any::Any)
            .downcast_ref::<datafusion::datasource::source::DataSourceExec>()
            && let Some(config) = (exec.data_source().as_ref() as &dyn std::any::Any)
                .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
            )
            && let Some(src) =
                (config.file_source().as_ref() as &dyn std::any::Any).downcast_ref::<VortexSource>()
        {
            assert!(src.options().scan_v2, "VortexSource must enable scan_v2");
            let encoded = datafusion_proto::bytes::physical_plan_to_bytes_with_extension_codec(
                Arc::clone(node),
                &codec,
            )
            .expect("encode DataSourceExec");
            let decoded = datafusion_proto::bytes::physical_plan_from_bytes_with_extension_codec(
                &encoded, task_ctx, &codec,
            )
            .expect("decode DataSourceExec");
            let decoded_exec = (decoded.as_ref() as &dyn std::any::Any)
                .downcast_ref::<datafusion::datasource::source::DataSourceExec>()
                .expect("decoded DataSourceExec");
            let decoded_cfg = (decoded_exec.data_source().as_ref() as &dyn std::any::Any)
                .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>()
                .expect("decoded FileScanConfig");
            let decoded_src = (decoded_cfg.file_source().as_ref() as &dyn std::any::Any)
                .downcast_ref::<VortexSource>()
                .expect("decoded VortexSource");
            assert!(
                decoded_src.options().scan_v2,
                "VortexPhysicalCodec must preserve scan_v2 = true"
            );
            found_vortex = true;
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    })
    .expect("walk plan");
    assert!(found_vortex, "plan must contain a VortexSource");
}

/// Sums the `bytes_scanned` counter across every node in `plan`.
///
/// # Panics
///
/// Panics if walking `plan` returns an error.
fn sum_plan_bytes_scanned(plan: &Arc<dyn ExecutionPlan>) -> usize {
    let mut total_bytes_scanned = 0_usize;
    datafusion::common::tree_node::TreeNode::apply(plan, |node| {
        if let Some(metrics) = node.metrics()
            && let Some(bytes) = metrics.sum_by_name("bytes_scanned")
        {
            total_bytes_scanned += bytes.as_usize();
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    })
    .expect("walk metrics");
    total_bytes_scanned
}

/// Scenario 5.1: `VortexSource` enables `scan_v2 = true` (preserved through
/// `VortexPhysicalCodec`), accepts `DynamicFilterPhysicalExpr` for TopK
/// (`ORDER BY ... LIMIT N`), returns exact rows, and reports non-zero
/// `bytes_scanned` metrics.
///
/// # Panics
/// Panics if `scan_v2` is not enabled, codec round-trip drops `scan_v2`,
/// TopK dynamic filter pushdown is absent, rows differ, or `bytes_scanned`
/// is zero.
#[tokio::test]
async fn vortex_v2_topk_dynamic_filter_and_codec_roundtrip() {
    let batch = large_batch(20_000);
    let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
    let table = HotTable::new_vortex(&file, batch.schema());

    let plan = table
        .plan("SELECT id, name FROM t ORDER BY id DESC LIMIT 10")
        .await;
    // Re-run DataFusion's FilterPushdown after HotTable swaps in VortexSource so
    // SortExec::TopK pushes its DynamicFilterPhysicalExpr into VortexSource.
    let plan = datafusion::physical_optimizer::PhysicalOptimizerRule::optimize(
        &datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new_post_optimization(),
        plan,
        table.context().state().config_options(),
    )
    .expect("FilterPushdown optimize");
    let display = datafusion::physical_plan::displayable(plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        display.contains("DynamicFilter"),
        "TopK plan must push DynamicFilter into VortexSource (scan_v2=true):\n{display}"
    );

    assert_vortex_source_scan_v2_codec_roundtrip(&plan, &table.context().task_ctx());

    let batches = datafusion::physical_plan::collect(Arc::clone(&plan), table.context().task_ctx())
        .await
        .expect("collect TopK");
    let ids: Vec<i64> = batches
        .iter()
        .flat_map(|b| {
            b.column(0)
                .as_primitive::<Int64Type>()
                .values()
                .iter()
                .copied()
        })
        .collect();
    let expected: Vec<i64> = (19_990..20_000).rev().collect();
    assert_eq!(ids, expected, "TopK must return exact top 10 rows");

    let total_bytes_scanned = sum_plan_bytes_scanned(&plan);
    assert!(
        total_bytes_scanned > 0,
        "V2 TopK scan must report non-zero bytes_scanned"
    );
}

/// Scenario 5.1: Hash join and selective filter on Vortex V2 return exact
/// rows and report truthful `bytes_scanned` and zone-pruning metrics.
///
/// # Panics
/// Panics if results are wrong or V2 scan metrics are missing.
#[tokio::test]
async fn vortex_v2_hash_join_and_selective_filter_report_truthful_metrics() {
    let batch = large_batch(20_000);
    let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
    let table = HotTable::new_vortex(&file, batch.schema());

    // Hash join with dynamic filter pushdown between two Vortex scans.
    let join_rows = table
        .sql(
            "SELECT a.id, a.name FROM t AS a \
             JOIN t AS b ON a.id = b.id \
             WHERE b.id IN (10, 15000, 19999) \
             ORDER BY a.id",
        )
        .await;
    let join_ids: Vec<i64> = join_rows
        .column(0)
        .as_primitive::<Int64Type>()
        .values()
        .to_vec();
    assert_eq!(join_ids, vec![10, 15_000, 19_999]);

    // Selective filter triggering V2 zone pruning.
    let filter_plan = table.plan("SELECT id, name FROM t WHERE id >= 19500").await;
    let batches =
        datafusion::physical_plan::collect(Arc::clone(&filter_plan), table.context().task_ctx())
            .await
            .expect("collect selective filter");
    let row_count: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(row_count, 500);

    let mut bytes_scanned = 0_usize;
    let mut page_rows_pruned = 0_usize;
    let mut rg_pruned = 0_usize;
    datafusion::common::tree_node::TreeNode::apply(&filter_plan, |node| {
        if let Some(metrics) = node.metrics() {
            for metric in metrics.iter() {
                match metric.value() {
                    datafusion::physical_plan::metrics::MetricValue::Count { name, count }
                        if name.as_ref() == "bytes_scanned" =>
                    {
                        bytes_scanned += count.value();
                    }
                    datafusion::physical_plan::metrics::MetricValue::PruningMetrics {
                        name,
                        pruning_metrics,
                    } if name.as_ref() == "page_index_rows_pruned" => {
                        page_rows_pruned += pruning_metrics.pruned();
                    }
                    datafusion::physical_plan::metrics::MetricValue::PruningMetrics {
                        name,
                        pruning_metrics,
                    } if name.as_ref() == "row_groups_pruned_statistics" => {
                        rg_pruned += pruning_metrics.pruned();
                    }
                    _ => {}
                }
            }
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    })
    .expect("walk metrics");
    assert!(
        bytes_scanned > 0,
        "V2 selective scan must report bytes_scanned"
    );
    assert!(
        page_rows_pruned > 0 || rg_pruned > 0,
        "V2 selective scan must report non-zero pruning metrics (page_rows_pruned={page_rows_pruned}, rg_pruned={rg_pruned})"
    );
}

/// Writes a sealed `total_rows` Variant + Bloom Vortex fixture into `warehouse`
/// at `path` and returns its schema and persisted byte length.
///
/// # Panics
///
/// Panics if `total_rows` overflows `i64`, batch construction fails, or storing
/// the sealed object fails.
async fn write_one_lane_variant_fixture(
    warehouse: &Arc<BifrostIcebergStorage>,
    path: &Path,
    total_rows: usize,
) -> (SchemaRef, u64) {
    let ids: Vec<i64> = (0..i64::try_from(total_rows).expect("rows fit i64")).collect();
    let names: Vec<String> = (0..total_rows).map(|i| format!("row-{i:06}")).collect();
    let regions: Vec<String> = (0..total_rows)
        .map(|i| format!(r#"{{"region":"r{}"}}"#, i % 16))
        .collect();
    let variants = variant_of(
        &regions.iter().map(|s| Some(s.as_str())).collect::<Vec<_>>(),
        None,
    );
    let mut v_meta = variant_field("v", true).metadata().clone();
    v_meta.insert(PARQUET_FIELD_ID.to_owned(), "3".to_owned());
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )])),
        Field::new("name", DataType::Utf8, false).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "2".to_owned(),
        )])),
        Field::new("v", variants.data_type().clone(), true).with_metadata(v_meta),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(names)),
            variants,
        ],
    )
    .expect("multi-batch Variant fixture");
    let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
    let size = file.len() as u64;
    warehouse
        .storage()
        .objects()
        .put(path, file.into())
        .await
        .expect("put vortex file");
    (schema, size)
}

/// Scenario 5.1: 1-lane execution (`scan_concurrency = Some(1)`) and
/// mid-scan stream cancellation over a multi-batch Variant + Bloom Vortex
/// file complete cleanly without deadlocking or leaking lanes.
///
/// # Panics
///
/// Panics if 1-lane execution deadlocks, does not produce multiple batches,
/// or fails to settle after mid-scan cancellation.
#[tokio::test]
async fn vortex_v2_one_lane_and_mid_scan_cancellation_complete_cleanly() {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::physical_plan::ExecutionPlan;

    const TOTAL_ROWS: usize = 20_000;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path = Path::from("tenant/one_lane_cancel.vortex");
    let (schema, size) = write_one_lane_variant_fixture(&warehouse, &path, TOTAL_ROWS).await;

    let make_one_lane_exec = || -> Arc<dyn ExecutionPlan> {
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            *FIXTURE_TENANT,
            &schema,
            true,
            Some(1),
        )
        .with_batch_size(8_192);
        let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
            .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                path.to_string(),
                size,
            )]))
            .build();
        DataSourceExec::from_data_source(config)
    };

    let ctx = datafusion::prelude::SessionContext::new();
    let plan = make_one_lane_exec();
    let mut stream = plan
        .execute(0, ctx.task_ctx())
        .expect("execute 1-lane partition 0");
    // Pull first batch from a >2-batch fixture and drop stream mid-scan.
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
        .await
        .expect("1-lane V2 Variant scan must not deadlock")
        .expect("at least one batch")
        .expect("first batch ok");
    assert!(
        first.num_rows() > 0 && first.num_rows() < TOTAL_ROWS,
        "fixture must span multiple batches for true mid-scan cancellation (got {} of {TOTAL_ROWS})",
        first.num_rows()
    );
    drop(stream);
    tokio::task::yield_now().await;

    // Follow-up 1-lane full scan must complete cleanly without stuck lanes.
    let followup = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        datafusion::physical_plan::collect(make_one_lane_exec(), ctx.task_ctx()),
    )
    .await
    .expect("follow-up 1-lane scan must not deadlock")
    .expect("follow-up 1-lane scan succeeds");
    let total: usize = followup.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total, TOTAL_ROWS);
}

/// Builds a persisted, sealed multi-column PCO/encoded Vortex file in `warehouse`
/// for decode-depot lifecycle tests and returns `(path, file_bytes, total_rows)`.
/// Builds the shared Arrow schema (with Iceberg field IDs) used by the
/// depot lifecycle fixture and production scans.
fn depot_lifecycle_schema() -> SchemaRef {
    use crate::tables::fields::PARQUET_FIELD_ID;

    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )])),
        Field::new("val", DataType::Int64, true).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "2".to_owned(),
        )])),
        Field::new("label", DataType::Utf8, false).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "3".to_owned(),
        )])),
    ]))
}

/// Writes a multi-column Vortex fixture file to `warehouse` for decode-buffer
/// depot lifecycle and prepared-lane window tests.
async fn write_depot_lifecycle_fixture(
    warehouse: &Arc<BifrostIcebergStorage>,
    path_str: &str,
    total_rows: usize,
) -> (Path, Bytes, usize) {
    let ids: Vec<i64> = (0..i64::try_from(total_rows).expect("rows fit i64")).collect();
    let vals: Vec<Option<i64>> = (0..total_rows)
        .map(|i| {
            if i % 19 == 0 {
                None
            } else {
                Some(i64::try_from((i * 37) % 10_003).expect("fits i64"))
            }
        })
        .collect();
    let labels: Vec<String> = (0..total_rows)
        .map(|i| format!("depot-item-{:04}", i % 128))
        .collect();
    let schema = depot_lifecycle_schema();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(Int64Array::from(vals)),
            Arc::new(StringArray::from(labels)),
        ],
    )
    .expect("depot fixture batch");
    let file_bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let path = Path::from(path_str);
    warehouse
        .storage()
        .objects()
        .put(&path, file_bytes.clone().into())
        .await
        .expect("put depot fixture");
    (path, file_bytes, total_rows)
}

/// Runs one production warehouse scan warmup on `path` and verifies the
/// shared [`DecodeBufferDepot`] activates and separates configured capacity
/// from resident parked bytes.
async fn run_depot_production_warmup(
    warehouse: &Arc<BifrostIcebergStorage>,
    depot: &DecodeBufferDepot,
    path: &Path,
    file_len: usize,
    total_rows: usize,
) {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::object_store::ObjectStoreUrl;

    depot.trim();
    depot.reset_stats();
    let schema = depot_lifecycle_schema();
    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        *FIXTURE_TENANT,
        &schema,
        true,
        Some(1),
    );
    let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
        .with_file_group(FileGroup::new(vec![PartitionedFile::new(
            path.to_string(),
            u64::try_from(file_len).expect("len fits u64"),
        )]))
        .build();
    let warmup_exec = DataSourceExec::from_data_source(config);
    let warmup_batches = datafusion::physical_plan::collect(
        Arc::clone(&warmup_exec) as Arc<dyn ExecutionPlan>,
        datafusion::prelude::SessionContext::new().task_ctx(),
    )
    .await
    .expect("warmup scan");
    assert_eq!(
        warmup_batches
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        total_rows
    );
    drop(warmup_batches);
    drop(warmup_exec);

    let warmup_report = decode_depot_report(depot);
    assert!(
        warmup_report.configured_capacity_bytes > 0
            && warmup_report.reserved_capacity_bytes == warmup_report.configured_capacity_bytes
            && warmup_report.resident_bytes > 0
            && warmup_report.backing_alloc_calls > 0,
        "warmup must populate depot and separate configured vs resident bytes (got {warmup_report:?})"
    );
}

/// Verifies a held decoded depot window stays bit-identical across a concurrent
/// window decode and across metadata-pressure auto-trimming of `depot`.
///
/// # Panics
///
/// Panics if held output bytes mutate, pressure fails to auto-trim `depot` to
/// zero reserved bytes, or decoding fails.
fn assert_held_depot_window_survives_pressure(
    lane: &mut PreparedDecodeLane,
    encoded_col: &vortex::array::ArrayRef,
    win_len: usize,
    depot: &DecodeBufferDepot,
    meta_resources: &OracleMetadataResources,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::arrays::PrimitiveArray;

    let held = lane.decode_window(0..win_len, ctx).expect("held window");
    let held_snapshot = held
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .expect("held prim")
        .as_slice::<i64>()
        .to_vec();
    let second_range = if encoded_col.len() >= win_len * 2 {
        win_len..win_len * 2
    } else {
        0..win_len
    };
    let concurrent = lane
        .decode_window(second_range, ctx)
        .expect("concurrent window");
    assert_eq!(
        held.clone()
            .execute::<PrimitiveArray>(ctx)
            .expect("re-read held")
            .as_slice::<i64>(),
        held_snapshot.as_slice(),
        "held output bytes must remain stable across subsequent decodes"
    );

    let snap = meta_resources.snapshot().expect("snapshot before pressure");
    let headroom = snap
        .plan
        .managed_memory_bytes
        .saturating_sub(snap.governed_memory_used_bytes);
    let _filler = (headroom > 0).then(|| {
        meta_resources
            .try_reserve_metadata(headroom)
            .expect("fill headroom")
    });
    let _trigger = meta_resources
        .try_reserve_metadata(4_096)
        .expect("pressure must auto-trim depot");
    assert_eq!(depot.reserved_bytes(), 0);
    assert_eq!(
        held.execute::<PrimitiveArray>(ctx)
            .expect("held after pressure")
            .as_slice::<i64>(),
        held_snapshot.as_slice()
    );

    drop(concurrent);
}

/// Verifies warmed depot windows recycle with zero backing allocations,
/// preserve a held output across concurrent decodes and memory-pressure
/// shrinking, and settle to zero retained/reserved bytes on cleanup.
///
/// # Panics
///
/// Panics if warmed windows perform backing allocations, held outputs mutate,
/// or pressure shrinking fails.
fn verify_steady_depot_windows_and_pressure(
    encoded_col: &vortex::array::ArrayRef,
    depot: &DecodeBufferDepot,
    meta_resources: &OracleMetadataResources,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::arrays::PrimitiveArray;

    const WINDOW_LEN: usize = 4_096;
    let mut lane = PreparedDecodeLane::new();
    lane.bind(encoded_col, None, None, None, ctx)
        .expect("bind lane");
    let win_len = WINDOW_LEN.min(encoded_col.len());
    drop(lane.decode_window(0..win_len, ctx).expect("warm window"));

    depot.reset_stats();
    let first_win = lane.decode_window(0..win_len, ctx).expect("steady win 1");
    let expected = first_win
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .expect("prim 1")
        .as_slice::<i64>()
        .to_vec();
    let decoded_rows = first_win.len();
    drop(first_win);

    let second_win = lane.decode_window(0..win_len, ctx).expect("steady win 2");
    assert_eq!(
        second_win
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .expect("prim 2")
            .as_slice::<i64>(),
        expected.as_slice()
    );
    assert!(decoded_rows + second_win.len() > 0);
    drop(second_win);

    let steady_report = decode_depot_report(depot);
    assert!(
        steady_report.pool_hits > 0,
        "expected depot reuse: {steady_report:?}"
    );
    assert_eq!(
        steady_report.backing_alloc_calls, 0,
        "steady equivalent windows must perform 0 backing allocations (got {steady_report:?})"
    );

    assert_held_depot_window_survives_pressure(
        &mut lane,
        encoded_col,
        win_len,
        depot,
        meta_resources,
        ctx,
    );
    lane.clear();
}

/// Verifies the complete decode-buffer depot recycling, held-output stability,
/// pressure shrinking, and zero-retention settlement lifecycle over persisted
/// encoded input opened through the production warehouse reader.
///
/// # Panics
///
/// Panics if depot reuse, zero warm backing allocations, held-output stability,
/// pressure shrinking, or final settlement fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g4_decode_buffer_depot_recycling_and_pressure() {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::object_store::ObjectStoreUrl;
    use futures_util::TryStreamExt as _;
    use vortex_datafusion::{VortexScanBatch, VortexSource};

    const TOTAL_ROWS: usize = 24_576;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let storage = warehouse.storage();
    let meta_resources = storage
        .metadata_resources()
        .expect("warehouse metadata_resources");
    let depot = meta_resources.decode_depot();
    let (path, file_bytes, total_rows) =
        write_depot_lifecycle_fixture(&warehouse, "tenant/g4_depot_lifecycle.vortex", TOTAL_ROWS)
            .await;

    run_depot_production_warmup(&warehouse, &depot, &path, file_bytes.len(), total_rows).await;

    let schema = depot_lifecycle_schema();
    let source_arc = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        *FIXTURE_TENANT,
        &schema,
        true,
        Some(1),
    );
    let vortex_source = source_arc
        .downcast_ref::<VortexSource>()
        .expect("VortexSource");
    let pf = PartitionedFile::new(
        path.to_string(),
        u64::try_from(file_bytes.len()).expect("len fits u64"),
    );
    let config =
        FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::clone(&source_arc))
            .with_file_group(FileGroup::new(vec![pf.clone()]))
            .build();
    let first_batch = vortex_source
        .open_scan_batches(Arc::clone(storage.objects()), &config, 0, pf)
        .expect("open_scan_batches")
        .await
        .expect("scan stream")
        .try_collect::<Vec<_>>()
        .await
        .expect("collect production raw batches")
        .into_iter()
        .next()
        .expect("at least one raw batch");
    let VortexScanBatch::Vortex(first_chunk) = first_batch else {
        panic!("expected raw VortexScanBatch::Vortex from production reader");
    };
    let encoded_col = {
        use vortex::array::arrays::Struct;
        use vortex::array::arrays::struct_::StructArrayExt as _;
        first_chunk
            .as_opt::<Struct>()
            .expect("struct chunk")
            .unmasked_field(1)
            .clone()
    };
    let mut ctx = vortex_source.vortex_session().create_execution_ctx();
    verify_production_ingest_lanes_reuse_depot(&encoded_col, &depot, &mut ctx);
    verify_steady_depot_windows_and_pressure(&encoded_col, &depot, meta_resources, &mut ctx);

    drop(ctx);
    drop(encoded_col);
    drop(first_chunk);
    drop(source_arc);
    depot.trim();
    let final_report = decode_depot_report(&depot);
    assert_eq!(final_report.reserved_capacity_bytes, 0);
    assert_eq!(final_report.resident_bytes, 0);
}

/// Verifies the production `peel_scan_batch_with_prepared_lanes` path retains
/// prepared decode lanes across compatible PCO windows while keeping the warmed
/// execution alive across `depot.reset_stats()`, achieving zero warm backing
/// allocations on subsequent windows.
///
/// # Panics
///
/// Panics if lane reuse, zero backing allocations, or segment parity fail.
fn verify_production_ingest_lanes_reuse_depot(
    encoded_col: &vortex::array::ArrayRef,
    depot: &DecodeBufferDepot,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex_datafusion::VortexScanBatch;

    const WIN_LEN: usize = 4_096;
    let win_len = WIN_LEN.min(encoded_col.len());
    let prim = encoded_col
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .expect("decode fixture prim");
    let pco_col = vortex::encodings::pco::Pco::from_primitive(prim.as_view(), 3, 0, ctx)
        .expect("pco encode fixture")
        .into_array();
    let pco_struct = StructArray::try_new(
        FieldNames::from(["val"]),
        vec![pco_col],
        prim.len(),
        Validity::NonNullable,
    )
    .expect("pco struct")
    .into_array();
    drop(prim);

    let file_id = Some(ObjectIdentity::from_path(
        "tenant/g4_depot_lifecycle.vortex",
        None,
    ));
    let mut lanes = vec![PreparedDecodeLane::new()];

    let warm_slice = pco_struct.slice(0..win_len).expect("warm slice");
    let warm_segs = crate::oracle::vortex_engine::peel_scan_batch_with_prepared_lanes(
        VortexScanBatch::Vortex(warm_slice),
        &[0],
        file_id,
        &mut lanes,
        ctx,
    )
    .expect("warm production ingest peel");
    assert_eq!(warm_segs.iter().map(|s| s.len).sum::<usize>(), win_len);
    drop(warm_segs);

    // Reset depot stats while keeping the warmed prepared lanes and execution
    // context alive, then issue two subsequent compatible windows.
    depot.reset_stats();
    for step in 0..2_usize {
        let start = if pco_struct.len() >= (step + 2) * win_len {
            (step + 1) * win_len
        } else {
            0
        };
        let slice = pco_struct
            .slice(start..(start + win_len))
            .expect("steady slice");
        let segs = crate::oracle::vortex_engine::peel_scan_batch_with_prepared_lanes(
            VortexScanBatch::Vortex(slice),
            &[0],
            file_id,
            &mut lanes,
            ctx,
        )
        .expect("steady production ingest peel");
        assert_eq!(segs.iter().map(|s| s.len).sum::<usize>(), win_len);
        drop(segs);
    }

    let report = decode_depot_report(depot);
    assert!(
        report.pool_hits > 0,
        "warmed production ingest lanes must reuse parked depot slabs: {report:?}"
    );
    assert_eq!(
        report.backing_alloc_calls, 0,
        "warmed production ingest lanes must perform 0 backing allocations: {report:?}"
    );
    assert_eq!(
        lanes[0].rebind_count(),
        1,
        "compatible consecutive windows on the same file/child must not rebind"
    );
    assert_eq!(lanes[0].windows_decoded(), 3);
    lanes[0].clear();
}

/// Asserts that one decoded `i64` window matches the sliced source values and
/// intersected parent/child validity masks.
fn assert_lane_window_matches(
    decoded: vortex::array::ArrayRef,
    window: Range<usize>,
    slice_offset: usize,
    raw_vals: &[i64],
    child_bits: &vortex::buffer::BitBuffer,
    parent_mask: &vortex::mask::Mask,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::arrays::PrimitiveArray;

    assert_eq!(decoded.len(), window.len());
    let prim = decoded
        .execute::<PrimitiveArray>(ctx)
        .expect("canonical prim");
    let valid_mask = prim
        .validity()
        .expect("validity")
        .execute_mask(prim.len(), ctx)
        .expect("mask");
    for (local, pos) in window.enumerate() {
        let orig = slice_offset + pos;
        let expected_valid = parent_mask.value(pos) && child_bits.value(orig);
        assert_eq!(
            valid_mask.value(local),
            expected_valid,
            "validity mismatch at sliced pos {pos}"
        );
        if expected_valid {
            assert_eq!(prim.as_slice::<i64>()[local], raw_vals[orig]);
        }
    }
}

/// Asserts that each of the 5 identity/validity transitions forces a rebind on
/// `lane` and verifies an all-null child window returns all-null rows.
fn assert_prepared_lane_rebind_triggers(
    lane: &mut PreparedDecodeLane,
    sliced: &vortex::array::ArrayRef,
    parent_mask: &vortex::mask::Mask,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;

    let file_b = ObjectIdentity::from_path("tenant/lane_b.vortex", None);
    assert!(
        lane.bind(sliced, Some(file_b), Some((1, 0)), Some(parent_mask), ctx)
            .expect("file rebind")
    );
    assert!(
        lane.bind(sliced, Some(file_b), Some((1, 1)), Some(parent_mask), ctx)
            .expect("dict rebind")
    );
    assert!(
        lane.bind(sliced, Some(file_b), Some((1, 1)), None, ctx)
            .expect("validity rebind")
    );
    let other_child = PrimitiveArray::new(
        vortex::buffer::Buffer::from((0..75_i64).collect::<Vec<_>>()),
        Validity::AllValid,
    )
    .into_array();
    assert!(
        lane.bind(&other_child, Some(file_b), Some((1, 1)), None, ctx)
            .expect("child rebind")
    );
    let i32_all_null = PrimitiveArray::new(
        vortex::buffer::Buffer::from(vec![0_i32; 16]),
        Validity::AllInvalid,
    )
    .into_array();
    assert!(
        lane.bind(&i32_all_null, Some(file_b), Some((1, 1)), None, ctx)
            .expect("type rebind")
    );
    let all_null_win = lane.decode_window(0..16, ctx).expect("all-null window");
    assert!(
        all_null_win
            .validity()
            .expect("validity")
            .execute_mask(16, ctx)
            .expect("mask")
            .all_false()
    );
    assert_eq!(lane.rebind_count(), 6);
}

/// Verifies [`PreparedDecodeLane`] preserves compatible preparation across
/// advancing windows and partial final tiles, rebinds on every incompatible
/// identity or validity transition, and intersects parent/child validity and
/// sliced offsets accurately.
///
/// # Panics
///
/// Panics if rebind counts, validity intersection, sliced offsets, or partial
/// tile values deviate from contract.
#[test]
fn g4_prepared_lane_boundaries_and_validity() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::BitBuffer;
    use vortex::mask::Mask;

    let session = oracle_vortex_session().fork();
    let mut ctx = session.create_execution_ctx();
    let raw_vals: Vec<i64> = (0..100).map(|i| i * 10).collect();
    let child_bits = BitBuffer::from_iter((0..100).map(|i| i % 7 != 0));
    let base_prim = PrimitiveArray::new(
        vortex::buffer::Buffer::from(raw_vals.clone()),
        Validity::from(child_bits.clone()),
    );
    let sliced = vortex::encodings::pco::Pco::from_primitive(base_prim.as_view(), 3, 0, &mut ctx)
        .expect("pco encode")
        .into_array()
        .slice(10..85)
        .expect("slice 10..85");
    let parent_mask = Mask::from_buffer(BitBuffer::from_iter(
        (0..75).map(|i| !(i % 5 == 0 || (32..64).contains(&i))),
    ));
    let file_a = ObjectIdentity::from_path("tenant/lane_a.vortex", None);

    let mut lane = PreparedDecodeLane::new();
    assert!(
        lane.bind(
            &sliced,
            Some(file_a),
            Some((1, 0)),
            Some(&parent_mask),
            &mut ctx
        )
        .expect("initial bind")
    );
    for window in [0..32_usize, 32..64, 64..75] {
        assert!(
            !lane
                .bind(
                    &sliced,
                    Some(file_a),
                    Some((1, 0)),
                    Some(&parent_mask),
                    &mut ctx
                )
                .expect("compatible window must not rebind")
        );
        let decoded = lane
            .decode_window(window.clone(), &mut ctx)
            .expect("decode");
        assert_lane_window_matches(
            decoded,
            window,
            10,
            &raw_vals,
            &child_bits,
            &parent_mask,
            &mut ctx,
        );
    }
    assert_eq!(lane.rebind_count(), 1);
    assert_eq!(lane.windows_decoded(), 3);
    assert_prepared_lane_rebind_triggers(&mut lane, &sliced, &parent_mask, &mut ctx);
    lane.clear();
    assert_production_ingest_prepared_lane_windows(
        &sliced,
        &raw_vals,
        &child_bits,
        &parent_mask,
        file_a,
        &mut ctx,
    );
}

/// Verifies `peel_scan_batch_with_prepared_lanes` (the production
/// `IngestWorkerRunner::ingest_batch` peel path) retains prepared lanes across
/// consecutive compatible windows of a parent-masked `StructArray`, preserves
/// exact values and validity, and rebinds on file-identity change.
///
/// # Panics
///
/// Panics if rebind counts, window counts, values, or validity diverge.
fn assert_production_ingest_prepared_lane_windows(
    sliced_pco: &vortex::array::ArrayRef,
    raw_vals: &[i64],
    child_bits: &vortex::buffer::BitBuffer,
    parent_mask: &vortex::mask::Mask,
    file_a: ObjectIdentity,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::StructArray;
    use vortex::array::validity::Validity;
    use vortex::dtype::{FieldNames, Nullability};
    use vortex_datafusion::VortexScanBatch;

    let struct_arr = StructArray::try_new(
        FieldNames::from(["val"]),
        vec![sliced_pco.clone()],
        sliced_pco.len(),
        Validity::from_mask(parent_mask.clone(), Nullability::Nullable),
    )
    .expect("parent-masked struct")
    .into_array();
    let mut lanes = vec![PreparedDecodeLane::new()];
    for window in [0..32_usize, 32..64, 64..75] {
        let win_chunk = struct_arr.slice(window.clone()).expect("slice struct");
        let segs = crate::oracle::vortex_engine::peel_scan_batch_with_prepared_lanes(
            VortexScanBatch::Vortex(win_chunk),
            &[0],
            Some(file_a),
            &mut lanes,
            ctx,
        )
        .expect("peel production struct window");
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].len, window.len());
        let crate::oracle::vortex_engine::vector::VortexColumn::Primitive {
            array,
            validity,
            offset,
            len,
        } = &segs[0].columns[0]
        else {
            panic!("expected Primitive decoded column from prepared lane");
        };
        assert_eq!((*offset, *len), (0, window.len()));
        for (local, pos) in window.enumerate() {
            let orig = 10 + pos;
            let expected_valid = parent_mask.value(pos) && child_bits.value(orig);
            assert_eq!(validity.value(local), expected_valid);
            if expected_valid {
                assert_eq!(array.as_slice::<i64>()[local], raw_vals[orig]);
            }
        }
    }
    assert_eq!(lanes[0].rebind_count(), 1);
    assert_eq!(lanes[0].windows_decoded(), 3);

    // Changing immutable file identity must force a rebind through the same path.
    let file_b = ObjectIdentity::from_path("tenant/lane_b_prod.vortex", None);
    let b_segs = crate::oracle::vortex_engine::peel_scan_batch_with_prepared_lanes(
        VortexScanBatch::Vortex(struct_arr.slice(0..16).expect("slice b")),
        &[0],
        Some(file_b),
        &mut lanes,
        ctx,
    )
    .expect("peel after file change");
    assert_eq!(b_segs[0].len, 16);
    assert_eq!(lanes[0].rebind_count(), 2);
    lanes[0].clear();
}

/// Builds `parts_count` PCO-encoded [`GatherPartColumn`] fixtures with
/// independent child and parent validity masks and returns the parts alongside
/// ground-truth global values and combined validity flags.
///
/// # Panics
///
/// Panics if row indices overflow `i64` or PCO encoding fails.
fn build_positional_gather_fixture(
    parts_count: usize,
    part_rows: usize,
    granule_rows: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> (Vec<GatherPartColumn>, Vec<i64>, Vec<bool>) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::BitBuffer;
    use vortex::mask::Mask;

    let mut global_vals = Vec::with_capacity(part_rows * parts_count);
    let mut global_valid = Vec::with_capacity(part_rows * parts_count);
    let mut parts = Vec::with_capacity(parts_count);

    for part_idx in 0..parts_count {
        let base = part_idx * part_rows;
        let raw_vals: Vec<i64> = (0..part_rows)
            .map(|i| i64::try_from(base + i).expect("fits i64") * 100 + 7)
            .collect();
        let child_valid =
            BitBuffer::from_iter((0..part_rows).map(|i| !(base + i).is_multiple_of(11)));
        let parent_valid_bits =
            BitBuffer::from_iter((0..part_rows).map(|i| !(base + i).is_multiple_of(13)));
        for (i, &val) in raw_vals.iter().enumerate() {
            global_vals.push(val);
            global_valid.push(child_valid.value(i) && parent_valid_bits.value(i));
        }
        let prim = PrimitiveArray::new(
            vortex::buffer::Buffer::from(raw_vals),
            Validity::from(child_valid),
        );
        let encoded = vortex::encodings::pco::Pco::from_primitive(prim.as_view(), 3, 0, ctx)
            .expect("pco encode")
            .into_array();
        parts.push(
            GatherPartColumn::new(encoded, Some(Mask::from_buffer(parent_valid_bits)))
                .with_granule_rows(granule_rows),
        );
    }
    (parts, global_vals, global_valid)
}

/// Asserts that both the scalar and typed `i64` positional gather paths match
/// `global_vals`/`global_valid` in exact `request` order and decode the
/// expected 7 granules distributed `3 + 2 + 2` across parts.
///
/// # Panics
///
/// Panics if gathered values, null flags, or decoded granule counts diverge.
fn assert_positional_gather_matches(
    gatherer: &mut CrossPartPositionalGatherer,
    parts: &[GatherPartColumn],
    request: &[u64],
    global_vals: &[i64],
    global_valid: &[bool],
    ctx: &mut vortex::array::ExecutionCtx,
) {
    let result = gatherer
        .gather_positions(parts, request, ctx)
        .expect("cross-part positional gather");
    assert_eq!(result.values.len(), request.len());
    assert_eq!(result.granules_decoded, 7);
    assert_eq!(result.granules_decoded_per_part, vec![3, 2, 2]);
    for (&pos_u64, scalar) in request.iter().zip(result.values.iter()) {
        let pos = usize::try_from(pos_u64).expect("fits usize");
        if global_valid[pos] {
            let val = scalar
                .as_primitive()
                .typed_value::<i64>()
                .expect("non-null i64");
            assert_eq!(val, global_vals[pos], "mismatch at global pos {pos}");
        } else {
            assert!(scalar.is_null(), "null mismatch at global pos {pos}");
        }
    }

    // Exercise reusable typed primitive gather path too.
    let mut vals_out = Vec::new();
    let mut valid_out = Vec::new();
    let prim_stats = gatherer
        .gather_i64_positions_into(parts, request, &mut vals_out, &mut valid_out, ctx)
        .expect("cross-part i64 gather");
    assert_eq!(prim_stats.granules_decoded, 7);
    assert_eq!(prim_stats.granules_decoded_per_part, vec![3, 2, 2]);
    for (idx, &pos_u64) in request.iter().enumerate() {
        let pos = usize::try_from(pos_u64).expect("fits usize");
        assert_eq!(valid_out[idx], global_valid[pos]);
        if global_valid[pos] {
            assert_eq!(vals_out[idx], global_vals[pos]);
        }
    }
}

/// Verifies row-position gathering preserves exact caller request order across
/// nonmonotonic indices, duplicates, child nulls, parent validity, and unmasked
/// nonnullable inputs, rejects out-of-bounds positions cleanly, and routes
/// eligible production `VortexTopKScanExec` Phase-2 gathers through
/// [`CrossPartPositionalGatherer`] with zero residual pool charge.
///
/// # Panics
///
/// Panics if gathered values, null positions, request ordering,
/// out-of-bounds rejection, production Phase-2 routing, or pool settlement
/// deviate from contract.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g4_row_position_gather_preserves_request_order() {
    const GRANULE_ROWS: usize = 128;
    const PART_ROWS: usize = 512; // 4 granules per part; 3 parts = 1,536 total rows.
    const PARTS: usize = 3;

    let session = oracle_vortex_session().fork();
    let mut ctx = session.create_execution_ctx();
    let (parts, global_vals, global_valid) =
        build_positional_gather_fixture(PARTS, PART_ROWS, GRANULE_ROWS, &mut ctx);

    // Unsorted cross-part request with duplicates, child-nulls, parent-nulls,
    // and both-nulls touching 7 distinct granules distributed 3 + 2 + 2:
    // Part 0 (0..512): granules 0 (rows 0, 7, 11, 13), 1 (row 143), 3 (rows 500, 511) -> 3 granules
    // Part 1 (512..1024): granules 0 (rows 512, 520), 2 (rows 800, 814) -> 2 granules
    // Part 2 (1024..1536): granules 1 (rows 1160, 1200), 3 (rows 1500, 1535) -> 2 granules
    let request: [u64; 18] = [
        1535, 500, 11, 800, 7, 500, 13, 1200, 0, 512, 7, 143, 1500, 511, 814, 1160, 520, 1535,
    ];

    let mut gatherer = CrossPartPositionalGatherer::new();
    assert_positional_gather_matches(
        &mut gatherer,
        &parts,
        &request,
        &global_vals,
        &global_valid,
        &mut ctx,
    );

    // Out-of-bounds global position must return a typed bounds error before decoding.
    let total_rows = u64::try_from(PART_ROWS * PARTS).expect("fits u64");
    let oob_err = gatherer
        .gather_positions(&parts, &[0, total_rows], &mut ctx)
        .expect_err("out-of-bounds global position must fail");
    assert!(
        matches!(
            oob_err,
            PositionalGatherError::PositionOutOfBounds {
                request_index: 1,
                position,
                total_rows: tr,
            } if position == total_rows && tr == total_rows
        ),
        "unexpected error variant: {oob_err:?}"
    );
    // Unmasked nonnullable parts must not panic on placeholder construction and
    // must preserve nonnullable input scalar types through both gathering APIs.
    assert_nonnullable_positional_gather_matches(&mut gatherer, &mut ctx);
    gatherer.clear();
    assert_production_phase2_positional_gather_parity().await;
}

/// Writes two multi-row Zoned Vortex parts for production Phase-2 positional
/// gather parity testing and returns `(schema, store, session)`.
///
/// # Panics
///
/// Panics if Arrow batch creation, Vortex conversion, or object-store writes fail.
async fn write_phase2_positional_gather_fixture() -> (
    SchemaRef,
    Arc<dyn ObjectStore>,
    vortex::session::VortexSession,
) {
    use arrow::array::StringArray;
    use object_store::memory::InMemory;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;

    let schema = Arc::new(Schema::new(vec![
        Field::new("sort_k", DataType::Int64, false),
        Field::new("tie_id", DataType::Int64, false),
        Field::new("payload_val", DataType::Int64, true),
        Field::new("payload_str", DataType::Utf8, true),
    ]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session = oracle_vortex_session().fork();
    let part_bases: [i64; 4] = [100, 10, 20, 200];
    for (part_idx, base) in part_bases.into_iter().enumerate() {
        let part = i64::try_from(part_idx).expect("fits i64");
        let sort_k: Vec<i64> = (0..12_i64).map(|r| base + r).collect();
        let tie_id: Vec<i64> = (0..12_i64).map(|r| part * 100 + r).collect();
        let pval: Vec<Option<i64>> = (0..12_i64)
            .map(|r| (r % 4 != 0).then_some(r * 7 + part))
            .collect();
        let pstr: Vec<Option<String>> = (0..12_i64)
            .map(|r| (r % 3 != 0).then(|| format!("p{part}-row-{r:02}")))
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(sort_k)),
                Arc::new(Int64Array::from(tie_id)),
                Arc::new(Int64Array::from(pval)),
                Arc::new(StringArray::from(pstr)),
            ],
        )
        .expect("phase2 part batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("to vortex");
        let path = Path::from(format!("g4_phase2_gather/part-{part}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write zoned part");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }
    (schema, store, session)
}

/// Verifies a real production `VortexTopKScanExec` query over multi-granule
/// Zoned Vortex files routes Phase-2 payload gathering through
/// [`CrossPartPositionalGatherer`], matches DataFusion SQL parity exactly, and
/// settles its owning [`RecordingMemoryPool`] to zero.
///
/// # Panics
///
/// Panics if file writing, SQL execution, positional-gather counter advance,
/// result parity, or memory-pool settlement fail.
async fn assert_production_phase2_positional_gather_parity() {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::memory_pool::MemoryPool;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use url::Url;
    use vortex_datafusion::VortexFormat;

    let (schema, store, session) = write_phase2_positional_gather_fixture().await;
    let pool = RecordingMemoryPool::new(64 << 20);
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(pool_dyn)
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(&Url::parse("memory://g4-p2-gather/").expect("url"), store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let opts =
        ListingOptions::new(Arc::new(VortexFormat::new(session))).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://g4-p2-gather/g4_phase2_gather/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let sql = "SELECT sort_k, tie_id, payload_val, payload_str FROM t ORDER BY sort_k ASC, tie_id ASC LIMIT 5 OFFSET 2";
    let base_plan = ctx
        .sql(sql)
        .await
        .expect("base sql")
        .create_physical_plan()
        .await
        .expect("base plan");
    let raw_plan = ctx
        .sql(sql)
        .await
        .expect("fused sql")
        .create_physical_plan()
        .await
        .expect("fused plan");
    let fused_plan = crate::oracle::fused::fuse_vortex_plans(raw_plan);
    let calls_before = crate::oracle::fused::top_k_scan::phase2_positional_gather_calls();
    let base_batches = collect(base_plan, ctx.task_ctx()).await.expect("base run");
    let fused_batches = collect(Arc::clone(&fused_plan), ctx.task_ctx())
        .await
        .expect("fused run");
    let calls_after = crate::oracle::fused::top_k_scan::phase2_positional_gather_calls();
    assert!(
        calls_after > calls_before,
        "production VortexTopKScanExec Phase-2 must route eligible gathers through CrossPartPositionalGatherer"
    );
    let base_cat = arrow::compute::concat_batches(&schema, &base_batches).expect("base concat");
    let fused_cat = arrow::compute::concat_batches(&schema, &fused_batches).expect("fused concat");
    assert_eq!(fused_cat, base_cat);
    assert_eq!(fused_cat.num_rows(), 5);
    drop(base_batches);
    drop(fused_batches);
    drop(base_cat);
    drop(fused_cat);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies both scalar and typed `i64` positional gather APIs on unmasked
/// nonnullable parts `[10, 11]` and `[20, 21]` requesting `[3, 0, 3]`,
/// requiring `[21, 10, 21]` with preserved nonnullable scalar dtypes.
///
/// # Panics
///
/// Panics if either gathering API fails, returns wrong values/nullability, or
/// decodes unexpected granule counts.
fn assert_nonnullable_positional_gather_matches(
    gatherer: &mut CrossPartPositionalGatherer,
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;

    let part0 = PrimitiveArray::new(
        vortex::buffer::Buffer::from(vec![10_i64, 11]),
        Validity::NonNullable,
    )
    .into_array();
    let part1 = PrimitiveArray::new(
        vortex::buffer::Buffer::from(vec![20_i64, 21]),
        Validity::NonNullable,
    )
    .into_array();
    let nn_parts = [
        GatherPartColumn::new(part0, None),
        GatherPartColumn::new(part1, None),
    ];
    let nn_request = [3_u64, 0, 3];
    let expected = [21_i64, 10, 21];

    let scalar_res = gatherer
        .gather_positions(&nn_parts, &nn_request, ctx)
        .expect("nonnullable scalar positional gather");
    assert_eq!(scalar_res.granules_decoded, 2);
    assert_eq!(scalar_res.granules_decoded_per_part, vec![1, 1]);
    let actual_scalars: Vec<i64> = scalar_res
        .values
        .iter()
        .map(|scalar| {
            assert!(
                !scalar.dtype().is_nullable(),
                "nonnullable input scalar dtype must be preserved, got {:?}",
                scalar.dtype()
            );
            scalar
                .as_primitive()
                .typed_value::<i64>()
                .expect("non-null i64")
        })
        .collect();
    assert_eq!(actual_scalars, expected);

    let mut vals_out = Vec::new();
    let mut valid_out = Vec::new();
    let typed_stats = gatherer
        .gather_i64_positions_into(&nn_parts, &nn_request, &mut vals_out, &mut valid_out, ctx)
        .expect("nonnullable i64 positional gather");
    assert_eq!(typed_stats.granules_decoded, 2);
    assert_eq!(typed_stats.granules_decoded_per_part, vec![1, 1]);
    assert_eq!(vals_out, expected);
    assert_eq!(valid_out, vec![true, true, true]);
}
