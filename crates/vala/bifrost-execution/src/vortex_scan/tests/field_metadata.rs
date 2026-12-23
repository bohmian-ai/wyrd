//! Range-instrumented proofs that a sealed wide file's optional metadata is
//! read per field and kind, once, and only on demand.
//!
//! Every read the store serves counts, the ones that open the file included.
//!
//! Every fixture object lives in a store that coalesces ranges like a remote
//! backend, so an unrelated segment swept up by coalescing fails these tests
//! as an unrelated request would.

use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;

use datafusion::logical_expr::{Expr, col, lit};

use super::*;
use crate::test_fixtures::HotTable;
use crate::vortex::evidence::VortexFileSizingSummary;
use bifrost_storage::scan_sizing::{FilePrunedBy, ScanScope, ScanSizer, VortexFileSizing};

/// Zone granule length the Bifrost writer uses.
const GRANULE: i64 = 8_192;
/// Granules in the fixture file.
const GRANULES: i64 = 8;
/// Columns whose repeated values arm an automatic Bloom.
const KEYS: usize = 5;

/// Metadata read, as `(column, kind)`.
type Touched = BTreeSet<(String, &'static str)>;

/// Value `n` of granule `granule` in every `key_*` column.
///
/// Granules cover disjoint ranges, so `key_value(g, None)` lies between the
/// zones of granules `g` and `g + 1`, inside the file's bounds but in no zone.
fn key_value(granule: i64, n: Option<i64>) -> String {
    let filler = "f".repeat(80);
    match n {
        Some(n) => format!("{:04}-{n:03}-{filler}", granule * 2),
        None => format!("{:04}-gap", granule * 2 + 1),
    }
}

/// One sealed wide file in a remote-like store, with empty caches.
struct WideFile {
    /// Table over the file, its warehouse, and its read log.
    table: HotTable,
    /// Table schema.
    schema: SchemaRef,
    /// Object length.
    len: u64,
    /// Byte range of every optional metadata segment.
    segments: Vec<(Range<u64>, String, &'static str)>,
}

impl WideFile {
    /// The fixture's schema and sealed bytes, with column `seq` ascending from
    /// `seq` and column `next` from `next`.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be written.
    fn sealed(seq: i64, next: i64) -> (SchemaRef, Bytes) {
        let rows = GRANULE * GRANULES;
        let mut fields = vec![field_with_id("seq", DataType::Int64, false, 1)];
        let mut columns: Vec<arrow::array::ArrayRef> =
            vec![Arc::new(Int64Array::from_iter_values(seq..seq + rows))];
        for key in 0..KEYS {
            let id = i32::try_from(key).expect("small") + 2;
            fields.push(field_with_id(
                &format!("key_{key}"),
                DataType::Utf8,
                false,
                id,
            ));
            // Even values only, shuffled, so an odd one is inside its zone.
            columns.push(Arc::new(StringArray::from_iter_values(
                (0..rows).map(|row| key_value(row / GRANULE, Some((row * 37 % 200) * 2))),
            )));
        }
        fields.push(field_with_id("next", DataType::Int64, false, 99));
        columns.push(Arc::new(Int64Array::from_iter_values(next..next + rows)));
        fields.push(field_with_id("tag", DataType::Utf8, false, 100));
        columns.push(Arc::new(StringArray::from_iter_values((0..rows).map(
            |row| {
                let hash = blake3::hash(&row.to_le_bytes()).to_hex();
                hash[..16].to_owned()
            },
        ))));
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(Arc::clone(&schema), columns).expect("wide batch");
        let bytes = write_sealed(&batch, &["tag"], *FIXTURE_TENANT);
        (schema, Bytes::from(bytes))
    }

    /// Writes and stores the fixture: ascending `seq` and
    /// `next`, [`KEYS`] automatic-Bloom columns, and a last column `tag` with a declared Bloom.
    ///
    /// # Panics
    ///
    /// Panics if the file cannot be written, lacks a metadata segment another
    /// test asserts on, or holds none close enough to its end for a generous
    /// footer read to sweep it up.
    async fn new() -> Self {
        let (schema, bytes) = Self::sealed(0, GRANULE * GRANULES);
        let len = bytes.len() as u64;
        let footer = open(bytes.to_vec()).footer().clone();
        let segments: Vec<_> = field_metadata_segments(&footer)
            .into_iter()
            .map(|(id, (field, kind))| {
                let spec = footer.segment_map()[id as usize];
                let kind = match kind {
                    MetadataKind::Zones => "zones",
                    MetadataKind::Bloom => "bloom",
                    MetadataKind::Ndv => "ndv",
                };
                (
                    spec.offset..spec.offset + u64::from(spec.length),
                    schema.field(field as usize).name().clone(),
                    kind,
                )
            })
            .collect();
        for column in ["seq", "key_1", "key_2", "key_4"] {
            for kind in ["zones", "bloom", "ndv"] {
                if (column, kind) == ("seq", "bloom") {
                    continue;
                }
                assert!(
                    segments
                        .iter()
                        .any(|(_, name, of)| name == column && *of == kind),
                    "{column} needs a {kind} segment: {segments:?}"
                );
            }
        }
        assert!(
            segments
                .iter()
                .any(|(range, ..)| range.end > len - FOOTER_WINDOW),
            "a footer read of {FOOTER_WINDOW} bytes must be caught: {segments:?}"
        );
        Self {
            table: HotTable::new_vortex_remote(&bytes, Arc::clone(&schema)).await,
            schema,
            len,
            segments,
        }
    }

    /// Opens the file as planning does, reading its footer and seal at most.
    ///
    /// # Panics
    ///
    /// Panics if the fixture storage has no metadata cache or the open fails.
    async fn cached(&self) -> Arc<CachedOpenedVortexFile> {
        let storage = self.table.warehouse().storage();
        open_cached_vortex_file(
            storage.objects(),
            storage.metadata_cache().expect("metadata cache"),
            VortexSegmentCaches {
                ranges: storage.data_cache(),
                immutable_file_cache: storage.immutable_file_cache(),
            },
            storage.metadata_resources(),
            *FIXTURE_TENANT,
            HotTable::VORTEX_OBJECT.to_owned(),
            self.len,
        )
        .await
        .expect("the wide file opens")
    }

    /// Store and caches for acquiring this file's metadata.
    ///
    /// # Panics
    ///
    /// Panics if the fixture storage has no range or file cache.
    fn access(&self) -> FieldMetadataAccess<'_> {
        let storage = self.table.warehouse().storage();
        FieldMetadataAccess {
            store: storage.objects(),
            ranges: storage.data_cache().expect("range cache"),
            file_cache: storage.immutable_file_cache().expect("file cache"),
            tenant: *FIXTURE_TENANT,
        }
    }

    /// Sizes the file under `filters` as Oracle does on a cold request.
    ///
    /// # Panics
    ///
    /// Panics if the file does not open or the predicate does not convert.
    async fn size(&self, filters: Vec<Expr>) -> VortexFileSizing {
        let cached = self.cached().await;
        let scope = ScanScope {
            columns: vec!["seq".to_owned()],
            filters,
        };
        let sizer = ScanSizer::new(&scope, &self.schema);
        let filter = sizer
            .vortex_filter_with_converter(oracle_expression_converter().as_ref())
            .expect("the predicate converts");
        let access = self.access();
        sizer
            .size_vortex_file_with_summary(
                cached.file(),
                || Some(cold_sizing_evidence(&access, &cached)),
                cached.sizing_summary(),
                &filter,
                self.len,
            )
            .await
    }

    /// Number of ranged reads so far.
    fn reads(&self) -> usize {
        self.table.reads().ranges(self.len).len()
    }

    /// Ranges of the reads after the first `since` that fetched optional
    /// metadata, in file order.
    ///
    /// # Panics
    ///
    /// Panics if a read touches a metadata segment without being exactly that
    /// segment, as a coalesced or speculative read would.
    fn metadata_reads(&self, since: usize) -> Vec<Range<u64>> {
        let mut reads = self.table.reads().ranges(self.len).split_off(since);
        reads.retain(|read| {
            let mut hit = self
                .segments
                .iter()
                .filter(|(range, ..)| read.start < range.end && range.start < read.end)
                .peekable();
            let touches = hit.peek().is_some();
            for (range, column, kind) in hit {
                assert_eq!(read, range, "{column} {kind} is read alone or not at all");
            }
            touches
        });
        reads.sort_by_key(|read| read.start);
        reads
    }

    /// Metadata fetched by the reads after the first `since`, with the number
    /// of reads that fetched it.
    ///
    /// # Panics
    ///
    /// Panics if [`Self::metadata_reads`] detects a read touching a metadata
    /// segment that is not strictly bounded to that exact segment.
    fn touched_since(&self, since: usize) -> (Touched, usize) {
        let reads = self.metadata_reads(since);
        let touched = self
            .segments
            .iter()
            .filter(|(range, ..)| reads.contains(range))
            .map(|(_, column, kind)| (column.clone(), *kind))
            .collect();
        (touched, reads.len())
    }

    /// Source of a scan over this file.
    ///
    /// # Panics
    ///
    /// Panics if the built source is not a Vortex source.
    fn source(&self) -> VortexSource {
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(self.table.warehouse())),
            *FIXTURE_TENANT,
            &self.schema,
            true,
            Some(1),
        );
        (source.as_ref() as &dyn std::any::Any)
            .downcast_ref::<VortexSource>()
            .expect("Vortex source")
            .clone()
    }
}

/// Builds the expected [`Touched`] set.
fn touched(expected: &[(&str, &'static str)]) -> Touched {
    expected
        .iter()
        .map(|(column, kind)| ((*column).to_owned(), *kind))
        .collect()
}

/// A projection reads no optional metadata: opening proves the file from its
/// footer and seal, and the scan reads payload alone.
///
/// # Panics
///
/// Panics if the scan fails, reads metadata, or builds a column's granules.
#[tokio::test]
async fn a_projection_reads_no_optional_metadata() {
    let wide = WideFile::new().await;
    let rows = wide.table.sql("SELECT key_3 FROM t").await;
    assert_eq!(i64::try_from(rows.num_rows()), Ok(GRANULE * GRANULES));
    assert_eq!(wide.touched_since(0), (Touched::new(), 0));
    let cached = wide.cached().await;
    let facts = cached.prepared_index().expect("file facts").value();
    assert!(facts.columns.iter().all(|c| !c.granules.is_resident()));
}

/// Sizing acquires exactly the predicate's zones, then its Blooms only while
/// the zones keep rows; the scan and a second sizing then read no metadata.
///
/// The same query run cold, with no sizing before it, reads the same metadata
/// ranges sizing did, so the two share segments rather than overlapping ones.
///
/// # Panics
///
/// Panics if a predicate reads unrelated, repeated, or missing metadata, is
/// pruned by the wrong evidence, or if sizing and execution read different
/// ranges or any byte twice.
#[tokio::test]
async fn sizing_acquires_predicate_metadata_in_order_and_the_scan_reuses_it() {
    let eq = |column: &str, value: String| col(column).eq(lit(value));
    let present = key_value(3, Some(10));
    let gap = key_value(3, None);
    // A predicate the file survives is also scanned; Oracle drops the others.
    let cases: Vec<(&str, Vec<Expr>, Touched, Option<String>)> = vec![
        (
            "a range reads its own zones",
            vec![col("seq").gt_eq(lit(GRANULE * 7))],
            touched(&[("seq", "zones")]),
            Some("seq >= 57344".to_owned()),
        ),
        (
            "an equality a zone admits reads that column's Bloom",
            vec![eq("key_1", present.clone())],
            touched(&[("key_1", "zones"), ("key_1", "bloom")]),
            Some(format!("key_1 = '{present}'")),
        ),
        (
            "a Bloom rules out what its zone admits",
            vec![eq("key_1", key_value(3, Some(11)))],
            touched(&[("key_1", "zones"), ("key_1", "bloom")]),
            None,
        ),
        (
            "an equality outside every zone reads no Bloom",
            vec![eq("key_1", gap.clone())],
            touched(&[("key_1", "zones")]),
            None,
        ),
        (
            "one column's zones spare another column's Bloom",
            vec![eq("key_2", present), eq("key_4", gap)],
            touched(&[("key_2", "zones"), ("key_4", "zones")]),
            None,
        ),
    ];
    for (name, filters, expected, survives) in cases {
        let wide = WideFile::new().await;
        wide.cached().await;
        assert_eq!(wide.metadata_reads(0), [], "{name}: open");

        let sizing = wide.size(filters.clone()).await;
        assert!(!sizing.fell_back, "{name}: sizing completes when cold");
        assert_eq!(sizing.keep, survives.is_some(), "{name}");
        let (read, fetched) = wide.touched_since(0);
        assert_eq!(read, expected, "{name}");
        let segments = wide
            .segments
            .iter()
            .filter(|(_, column, kind)| expected.contains(&(column.clone(), *kind)))
            .count();
        assert_eq!(fetched, segments, "{name}: each segment is read once");

        let sizing_meta_reads = wide.metadata_reads(0);
        let sized = wide.reads();
        assert_eq!(wide.size(filters).await, sizing, "{name}: warm sizing");
        assert_eq!(wide.reads(), sized, "{name}: warm sizing reads nothing");
        let Some(predicate) = survives else {
            continue;
        };
        let query = format!("SELECT seq FROM t WHERE {predicate}");
        let rows = wide.table.sql(&query).await;
        assert!(rows.num_rows() > 0, "{name}");
        assert!(
            wide.metadata_reads(sized).is_empty(),
            "{name}: scan must not fetch additional metadata after sizing"
        );
        let (by_sizing, by_scan) = {
            let mut by_sizing = wide.table.reads().ranges(wide.len);
            let by_scan = by_sizing.split_off(sized);
            (by_sizing, by_scan)
        };
        assert!(
            !overlaps(&by_scan, &by_sizing),
            "{name}: the scan repeats no byte sizing read: {by_scan:?} after {by_sizing:?}"
        );
        let scanned = wide.reads();
        assert_eq!(wide.table.sql(&query).await, rows, "{name}: warm scan");
        assert_eq!(wide.reads(), scanned, "{name}: a warm scan reads nothing");

        let unsized_file = WideFile::new().await;
        assert_eq!(
            unsized_file.table.sql(&query).await,
            rows,
            "{name}: cold scan"
        );
        assert_eq!(
            unsized_file.metadata_reads(0),
            sizing_meta_reads,
            "{name}: a cold scan reads the exact metadata ranges sizing read"
        );
    }
}

/// A declared `wyrd.bloom.v2` is acquired on demand like an automatic one.
///
/// # Panics
///
/// Panics if the Bloom does not rule the file out or sizing falls back.
#[tokio::test]
async fn a_declared_bloom_is_acquired_for_its_equality() {
    let wide = WideFile::new().await;
    let absent = "8000000000000000";
    let sizing = wide.size(vec![col("tag").eq(lit(absent))]).await;
    assert!(!sizing.fell_back);
    assert_eq!(sizing.pruned_by, Some(FilePrunedBy::Bloom));
    assert_eq!(
        wide.touched_since(0).0,
        touched(&[("tag", "zones"), ("tag", "bloom")]),
        "the column's own evidence is read and no other's"
    );
}

/// Concurrent cold requests share one read of each segment, and a request
/// dropped while it leads leaves the others to finish.
///
/// # Panics
///
/// Panics if a segment is read twice or a surviving request falls back.
#[tokio::test]
async fn concurrent_misses_share_one_acquisition_and_survive_a_dropped_leader() {
    let wide = Arc::new(WideFile::new().await);
    wide.cached().await;
    let request = || {
        let wide = Arc::clone(&wide);
        tokio::spawn(async move {
            wide.size(vec![col("key_1").eq(lit(key_value(3, Some(11))))])
                .await
        })
    };
    wide.table.reads().hold_reads();
    let leader = request();
    wide.table.reads().read_parked().await;
    let followers = [request(), request(), request()];
    while wide.access().file_cache.stats()[1].coalesced < 3 {
        tokio::task::yield_now().await;
    }
    let parked = wide.reads();
    leader.abort();
    assert!(leader.await.expect_err("aborted").is_cancelled());
    wide.table.reads().release_reads();
    for follower in followers {
        let sizing = follower.await.expect("follower");
        assert!(!sizing.fell_back);
        assert!(!sizing.keep, "the Bloom rules the file out");
    }
    assert_eq!(
        wide.touched_since(parked),
        (touched(&[("key_1", "zones"), ("key_1", "bloom")]), 2),
        "the dropped read is retried once and shared"
    );
}

/// A refused reservation and a failed read both keep every row and report a
/// fallback; nothing partial stays behind, so the next request succeeds.
///
/// # Panics
///
/// Panics if refusal reads, or a fallback is reported as complete or cached.
#[tokio::test]
async fn refused_and_failed_acquisitions_fall_back_and_recover() {
    use object_store::ObjectStoreExt as _;

    let wide = WideFile::new().await;
    wide.cached().await;
    let filters = || vec![col("key_1").eq(lit(key_value(3, Some(11))))];
    let opened = wide.reads();

    let file_cache = Arc::clone(wide.access().file_cache);
    file_cache.set_prepared_indexes_cap_for_test(Some(1));
    let refused = wide.size(filters()).await;
    assert!(refused.fell_back, "a refusal is not complete evidence");
    assert_eq!(wide.reads(), opened, "a refusal reads nothing");
    file_cache.set_prepared_indexes_cap_for_test(None);

    let object = Path::from(HotTable::VORTEX_OBJECT);
    let store = Arc::clone(wide.table.warehouse().storage().objects());
    let bytes = store
        .get(&object)
        .await
        .expect("object")
        .bytes()
        .await
        .expect("bytes");
    store.delete(&object).await.expect("delete");
    let failed = wide.size(filters()).await;
    assert!(failed.fell_back, "a failed read is not complete evidence");
    assert!(failed.keep, "unknown evidence keeps the file");

    store.put(&object, bytes.into()).await.expect("restore");
    let recovered = wide.size(filters()).await;
    assert!(!recovered.fell_back);
    assert!(!recovered.keep, "the Bloom rules the file out");

    verify_live_source_refusal_and_failure().await;
}

/// Exercises inner [`FieldMetadataSegments`] refusal and failure against a
/// live object-store-backed [`VortexFile`] so falling through to the live
/// `payload` source on refusal or failure cannot pass undetected behind
/// [`CacheOnlySegments`].
///
/// # Panics
///
/// Panics if refusal touches storage or succeeds, failure succeeds, or
/// recovery fails after restoring the object.
async fn verify_live_source_refusal_and_failure() {
    use object_store::ObjectStoreExt as _;

    let live_wide = WideFile::new().await;
    let live_cached = live_wide.cached().await;
    let live_source = live_wide.source();
    let live_store = Arc::clone(live_wide.table.warehouse().storage().objects());
    let live_part = PartitionedFile::new(HotTable::VORTEX_OBJECT, live_wide.len);
    let live_file = open_session_vortex_file(live_source.vortex_session(), &live_store, &live_part)
        .await
        .expect("live vortex file opens");
    let wrapped = acquire_session_metadata(
        live_source.vortex_session(),
        &live_store,
        &live_part,
        live_file,
    );
    let zone_seg = field_metadata_segments(live_cached.file().footer())
        .into_iter()
        .find_map(|(seg_id, (field, kind))| {
            (field == 3 && kind == MetadataKind::Zones).then_some(SegmentId::from(seg_id))
        })
        .expect("key_2 zones segment");
    let live_cache = Arc::clone(live_wide.access().file_cache);
    let after_open = live_wide.reads();

    live_cache.set_prepared_indexes_cap_for_test(Some(1));
    assert!(
        wrapped.segment_source().request(zone_seg).await.is_err(),
        "refused metadata read on a live file must fail instead of falling through to live payload"
    );
    assert_eq!(
        live_wide.reads(),
        after_open,
        "refused metadata read on a live file must issue zero storage reads"
    );
    live_cache.set_prepared_indexes_cap_for_test(None);

    let object = Path::from(HotTable::VORTEX_OBJECT);
    let live_bytes = live_store
        .get(&object)
        .await
        .expect("live object")
        .bytes()
        .await
        .expect("live bytes");
    live_store.delete(&object).await.expect("delete live");
    let before_fail = live_wide.reads();
    assert!(
        wrapped.segment_source().request(zone_seg).await.is_err(),
        "failed metadata read on a live file must return an error"
    );
    assert_eq!(
        live_wide.reads() - before_fail,
        1,
        "failed metadata read on a live file must attempt exactly one governed read and never retry via live payload"
    );

    live_store
        .put(&object, live_bytes.into())
        .await
        .expect("restore live");
    assert!(
        wrapped.segment_source().request(zone_seg).await.is_ok(),
        "restored live-source metadata read must recover cleanly"
    );
}

/// The cache-only handle never reads: without an acquiring boundary a cold
/// predicate falls back.
///
/// # Panics
///
/// Panics if sizing reads the store or claims to be complete.
#[tokio::test]
async fn a_cache_only_handle_never_reads() {
    let wide = WideFile::new().await;
    let cached = wide.cached().await;
    let opened = wide.reads();
    let scope = ScanScope {
        columns: vec!["seq".to_owned()],
        filters: vec![col("seq").gt_eq(lit(GRANULE * 7))],
    };
    let sizer = ScanSizer::new(&scope, &wide.schema);
    let filter = sizer
        .vortex_filter_with_converter(oracle_expression_converter().as_ref())
        .expect("the predicate converts");
    let summary = VortexFileSizingSummary::from_footer(cached.file().footer());
    let sizing = sizer
        .size_vortex_file_with_summary(cached.file(), || None, &summary, &filter, wide.len)
        .await;
    assert!(sizing.fell_back);
    assert_eq!(wide.reads(), opened);
}

/// One field's granules are built once from its zones alone, charged on their
/// own entry, and never published by a cancelled or refused build.
///
/// # Panics
///
/// Panics if another field is read or built, a refused or cancelled demand
/// publishes, or a warm demand reads.
#[tokio::test]
async fn field_granules_are_acquired_once_and_only_on_demand() {
    let wide = WideFile::new().await;
    let cached = wide.cached().await;
    let facts = cached.prepared_index().expect("file facts");
    let source = wide.source();
    let store = Arc::clone(wide.table.warehouse().storage().objects());
    let file = PartitionedFile::new(HotTable::VORTEX_OBJECT, wide.len);
    let demand = |cancel: Option<tokio_util::sync::CancellationToken>| {
        let (source, store, file, facts) = (
            source.clone(),
            Arc::clone(&store),
            file.clone(),
            Arc::clone(facts),
        );
        async move {
            acquire_column_granules(
                source.vortex_session(),
                &store,
                &file,
                (facts.value(), 3),
                cancel.as_ref(),
            )
            .await
        }
    };
    let resident = || {
        let columns = &facts.value().columns;
        columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.granules.is_resident())
            .map(|(field, _)| field)
            .collect::<Vec<_>>()
    };
    let opened = wide.reads();

    let file_cache = Arc::clone(wide.access().file_cache);
    file_cache.set_prepared_indexes_cap_for_test(Some(1));
    demand(None).await.expect("a refusal is not an error");
    assert_eq!((resident(), wide.reads()), (vec![], opened));
    file_cache.set_prepared_indexes_cap_for_test(None);

    wide.table.reads().hold_reads();
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancelled = tokio::spawn(demand(Some(cancel.clone())));
    wide.table.reads().read_parked().await;
    cancel.cancel();
    assert!(cancelled.await.expect("joined").is_err());
    assert_eq!(resident(), Vec::<usize>::new());

    let abandoned = wide.reads();
    let done = Arc::new(AtomicUsize::new(0));
    let demands: Vec<_> = (0..4)
        .map(|_| {
            let (demand, done) = (demand(None), Arc::clone(&done));
            tokio::spawn(async move {
                demand.await.expect("granules");
                done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        })
        .collect();
    wide.table.reads().read_parked().await;
    assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 0);
    wide.table.reads().release_reads();
    for demand in demands {
        demand.await.expect("joined");
    }
    assert_eq!(resident(), vec![3]);
    assert_eq!(
        wide.touched_since(abandoned),
        (touched(&[("key_2", "zones")]), 1)
    );
    let granules = &facts.value().columns[3].granules;
    assert_eq!(i64::try_from(granules.len()), Ok(GRANULES));
    assert!(granules.iter().all(|granule| granule.exact));

    let warm = wide.reads();
    demand(None).await.expect("warm granules");
    assert_eq!(wide.reads(), warm);
}

/// Rewriting an object in place never lets the new generation be described by
/// the old one's statistics: every key carries the generation, so the second
/// demand reads its own zones although path, length and field are unchanged.
///
/// # Panics
///
/// Panics if the rewrite changes anything but the generation and the values,
/// or either generation is given the other's statistics.
#[tokio::test]
async fn a_rewritten_object_never_reuses_stale_field_statistics() {
    use object_store::ObjectStoreExt as _;

    let wide = WideFile::new().await;
    let store = Arc::clone(wide.table.warehouse().storage().objects());
    let object = Path::from(HotTable::VORTEX_OBJECT);
    let source = wide.source();
    let mut generations = Vec::new();
    // Exchanging two columns' values rewrites both at an unchanged length.
    let (low, high) = (1 << 20, (1 << 20) + GRANULE * GRANULES);
    for (minimum, other) in [(low, high), (high, low)] {
        let (_, bytes) = WideFile::sealed(minimum, other);
        store
            .put(&object, bytes.clone().into())
            .await
            .expect("write a generation");
        let meta = store.head(&object).await.expect("head");
        let opened = open(bytes.to_vec());
        let facts = build_prepared_file_facts(opened.footer(), Some(wide.schema.as_ref()));
        let session = source.vortex_session();
        let file = PartitionedFile::from(meta.clone());
        let expected = Some(StatScalar::I64(minimum));
        let before = wide.reads();
        // Segments first, before anything that opens the path can drop what
        // the previous generation left cached.
        let acquired = acquire_session_metadata(session, &store, &file, opened);
        let granules = build_column_granules(&acquired, 0, session)
            .await
            .expect("zones");
        assert_eq!(
            granules.0[0].min, expected,
            "segments are this generation's"
        );
        acquire_column_granules(session, &store, &file, (&facts, 0), None)
            .await
            .expect("granules");
        assert!(wide.reads() > before, "each generation is read");
        assert_eq!(
            facts.columns[0].granules[0].min, expected,
            "the statistics describe this generation's values"
        );
        generations.push((
            meta.size,
            meta.e_tag.expect("the store versions its objects"),
        ));
    }
    assert_eq!(
        generations[0].0, generations[1].0,
        "the length is unchanged"
    );
    assert_ne!(generations[0].1, generations[1].1);
}
