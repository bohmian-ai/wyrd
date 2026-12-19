//! Shared-owner budget tests for the prepared file index a scan plan borrows:
//! repeated scans across both footer-cache lookup branches share one charged
//! index without copying it, keep its charge across eviction, and isolate it
//! by tenant.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::SchemaRef;
use datafusion::config::ConfigOptions;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfig, FileSource, ParquetSource};
use datafusion::datasource::source::DataSourceExec;
use datafusion::physical_plan::ExecutionPlan;
use wyrd_spec::DataTenantId;

use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::hot_files::{HotFileSource, HotObjects, hot_file_scan_with_statistics};
use crate::storage::file_cache::{
    GranuleStats, ObjectIdentity, PreparedColumnStats, PreparedFileIndex, PreparedIndexKey,
    StatScalar,
};

/// Returns the Arrow write schema of the spans projection fixture: optional
/// `unused_payload`, `duration_ms`, and `status_code`, and the required
/// `event_time`, carrying Iceberg field ids 1 through 4.
///
/// # Panics
///
/// Panics if the fixture Iceberg schema cannot be built or converted.
fn projection_schema() -> SchemaRef {
    use iceberg::spec::{NestedField, PrimitiveType, Schema as IcebergSchema, Type};

    let optional = |id: i32, name: &str, kind: PrimitiveType| {
        Arc::new(NestedField::optional(id, name, Type::Primitive(kind)))
    };
    let schema = IcebergSchema::builder()
        .with_fields(vec![
            optional(1, "unused_payload", PrimitiveType::String),
            optional(2, "duration_ms", PrimitiveType::Long),
            optional(3, "status_code", PrimitiveType::String),
            Arc::new(NestedField::required(
                4,
                crate::test_fixtures::FIXTURE_TIME_COLUMN,
                Type::Primitive(PrimitiveType::Timestamptz),
            )),
        ])
        .build()
        .expect("fixture Iceberg schema");
    Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("fixture Arrow schema"))
}

/// Builds a projection-fixture `RecordBatch` with explicit `duration_ms`
/// (nullable) and `event_time` values.
///
/// # Panics
///
/// Panics if `durations` and `times` have different lengths or fail Arrow
/// `RecordBatch` validation against `schema`.
fn exact_stats_batch(schema: &SchemaRef, durations: &[Option<i64>], times: &[i64]) -> RecordBatch {
    let n = durations.len();
    let payloads: Vec<&str> = (0..n).map(|_| "payload").collect();
    let statuses: Vec<&str> = (0..n).map(|_| "STATUS_CODE_OK").collect();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(StringArray::from(payloads)) as ArrayRef,
            Arc::new(Int64Array::from(durations.to_vec())) as ArrayRef,
            Arc::new(StringArray::from(statuses)) as ArrayRef,
            Arc::new(TimestampMicrosecondArray::from(times.to_vec()).with_timezone("+00:00"))
                as ArrayRef,
        ],
    )
    .expect("fixture batch")
}

/// Writes `batches` as sealed Vortex objects for their tenants under a
/// warehouse with the metadata and immutable file caches, returning
/// `(tempdir, storage, cached_snapshot)`.
///
/// # Panics
///
/// Panics if the temporary directory cannot be created, any sealed Vortex
/// object cannot be written, or batch sizes overflow `u64`.
fn sealed_fixture(
    batches: &[(DataTenantId, RecordBatch)],
) -> (
    tempfile::TempDir,
    Arc<BifrostIcebergStorage>,
    Arc<crate::catalog::CachedPinnedSnapshot>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root_url = format!("file://{}", dir.path().display());
    let storage = crate::storage::BifrostStorage::for_test(dir.path(), true);
    let objects = Arc::new(BifrostIcebergStorage::new(storage, &root_url));

    let mut data_files = Vec::with_capacity(batches.len());
    std::fs::create_dir_all(dir.path().join("tenant/spans")).expect("create tenant dir");
    for (idx, (file_tenant, batch)) in batches.iter().enumerate() {
        let bytes = crate::vortex::tests::write_sealed(batch, &[], *file_tenant);
        let rel = format!("tenant/spans/part-{idx}.vortex");
        std::fs::write(dir.path().join(&rel), &bytes).expect("write sealed vortex object");
        data_files.push(crate::catalog::CachedSnapshotDataFile {
            data_file_path: format!("{root_url}/{rel}"),
            file_size_in_bytes: u64::try_from(bytes.len()).expect("size fits u64"),
            record_count: u64::try_from(batch.num_rows()).expect("rows fit u64"),
            lower_bounds: HashMap::new(),
            upper_bounds: HashMap::new(),
            null_value_counts: HashMap::new(),
            nan_value_counts: HashMap::new(),
        });
    }
    let mut snapshot = crate::catalog::CachedPinnedSnapshot::empty_for_test();
    snapshot.data_files = data_files;
    (dir, objects, Arc::new(snapshot))
}

/// Extracts the single [`crate::fused::top_k_scan::PartSortEvidence`]
/// attached to the first `PartitionedFile` inside a `DataSourceExec`.
///
/// # Panics
///
/// Panics if `plan` is not a `DataSourceExec` backed by a `FileScanConfig`
/// carrying a `PartitionedFile` with `PartSortEvidence`.
fn extract_single_sort_evidence(
    plan: &Arc<dyn ExecutionPlan>,
) -> crate::fused::top_k_scan::PartSortEvidence {
    let exec = (plan.as_ref() as &dyn std::any::Any)
        .downcast_ref::<DataSourceExec>()
        .expect("plan must be DataSourceExec");
    let cfg = (exec.data_source().as_ref() as &dyn std::any::Any)
        .downcast_ref::<FileScanConfig>()
        .expect("data source must be FileScanConfig");
    let file = cfg
        .file_groups
        .iter()
        .flat_map(FileGroup::iter)
        .next()
        .expect("plan must contain one PartitionedFile");
    file.extensions
        .get::<crate::fused::top_k_scan::PartSortEvidence>()
        .expect("PartitionedFile must carry PartSortEvidence")
        .clone()
}

/// Builds a wide multi-granule [`PreparedFileIndex`] fixture (`> 1 MiB`) for
/// pointer-sharing and budget tests.
///
/// # Panics
///
/// Panics if integer range conversions overflow.
fn build_wide_prepared_index(num_columns: u32, granules_per_col: usize) -> PreparedFileIndex {
    let wide_columns: Vec<PreparedColumnStats> = (1..=num_columns)
        .map(|col_id| {
            let granules: Vec<GranuleStats> = (0..granules_per_col)
                .map(|g| {
                    let start = u64::try_from(g * 8_192).expect("start fits u64");
                    let end = start + 8_192;
                    let lo = i64::try_from(g * 100).expect("lo fits i64");
                    let hi = lo + 99;
                    GranuleStats {
                        row_range: (start, end),
                        min: Some(StatScalar::I64(lo)),
                        max: Some(StatScalar::I64(hi)),
                        non_null: Some(8_192),
                        null_count: Some(0),
                        nan_count: None,
                        sum_i128: Some(i128::from(lo) * 8_192),
                        sum_overflow: false,
                        dict_code_range: None,
                        exact: true,
                    }
                })
                .collect();
            PreparedColumnStats {
                col_id,
                file_stats: GranuleStats {
                    row_range: (0, u64::try_from(granules_per_col * 8_192).expect("rows")),
                    min: Some(StatScalar::I64(0)),
                    max: Some(StatScalar::I64(
                        i64::try_from(granules_per_col * 100).expect("hi"),
                    )),
                    non_null: Some(u32::try_from(granules_per_col * 8_192).expect("nn")),
                    null_count: Some(0),
                    nan_count: None,
                    sum_i128: None,
                    sum_overflow: false,
                    dict_code_range: None,
                    exact: true,
                },
                granules,
            }
        })
        .collect();
    PreparedFileIndex {
        row_count: u64::try_from(granules_per_col * 8_192).expect("row_count"),
        granule_rows: 8_192,
        columns: wide_columns,
    }
}

/// Attaches a single ascending `SortOrder` (id 1) to `base_snapshot` for
/// `location`.
///
/// # Panics
///
/// Panics if `base_snapshot` is not uniquely owned or the sort order fails
/// validation.
fn attach_fixture_sort_order(
    base_snapshot: Arc<crate::catalog::CachedPinnedSnapshot>,
    location: &str,
) -> Arc<crate::catalog::CachedPinnedSnapshot> {
    let sort_order = iceberg::spec::SortOrder::builder()
        .with_order_id(1)
        .with_sort_field(
            iceberg::spec::SortField::builder()
                .source_id(1)
                .transform(iceberg::spec::Transform::Identity)
                .direction(iceberg::spec::SortDirection::Ascending)
                .null_order(iceberg::spec::NullOrder::Last)
                .build(),
        )
        .build_unbound()
        .expect("valid sort order");
    let mut snapshot = Arc::into_inner(base_snapshot).expect("unique test snapshot");
    snapshot.sort_orders.insert(1, sort_order);
    snapshot.file_sort_order_ids.insert(location.to_owned(), 1);
    Arc::new(snapshot)
}

/// Verifies every plan in `plans` shares pointer-identical `PreparedFileIndex`,
/// `columns`, and `granules` backing with `expected`.
///
/// # Panics
///
/// Panics if any plan lacks `PreparedFileIndex` or copied any backing vector.
fn assert_shared_prepared_index_plans(
    plans: &[Arc<dyn ExecutionPlan>],
    expected: &PreparedFileIndex,
    branch: &str,
) {
    for plan in plans {
        let evidence = extract_single_sort_evidence(plan);
        let idx = evidence
            .prepared_index
            .as_ref()
            .unwrap_or_else(|| panic!("{branch} must attach PreparedFileIndex"));
        assert!(
            std::ptr::eq(idx.as_index(), expected),
            "{branch} must share pointer-identical PreparedFileIndex"
        );
        assert!(
            std::ptr::eq(idx.columns.as_ptr(), expected.columns.as_ptr()),
            "{branch} must not copy PreparedColumnStats vec"
        );
        assert!(
            std::ptr::eq(
                idx.columns[0].granules.as_ptr(),
                expected.columns[0].granules.as_ptr(),
            ),
            "{branch} must not copy GranuleStats vec"
        );
    }
}

/// Fixture owning the storage, caches, snapshot, and tenant identities for
/// [`prepared_index_shared_owner_budget`].
struct PreparedIndexBudgetHarness {
    /// Temporary warehouse directory kept alive for `objects`.
    _dir: tempfile::TempDir,
    /// Arrow write schema of the fixture file.
    schema: SchemaRef,
    /// Warehouse Iceberg storage with metadata and immutable file caches.
    objects: Arc<BifrostIcebergStorage>,
    /// Snapshot carrying sort order metadata for `hot_file`.
    snapshot: Arc<crate::catalog::CachedPinnedSnapshot>,
    /// Single sealed file under test.
    hot_file: HotFileSource,
    /// Warehouse-relative path for `hot_file`.
    rel_path: String,
    /// Owner tenant for the admitted index.
    tenant_a: DataTenantId,
    /// Foreign tenant verifying strict tenant isolation.
    tenant_b: DataTenantId,
    /// Cache key for `tenant_a`'s prepared index.
    key_a: PreparedIndexKey,
    /// Retained byte size of the wide prepared index fixture.
    index_retained_bytes: usize,
}

impl PreparedIndexBudgetHarness {
    /// Column count for the realistic-scale wide index fixture.
    const NUM_COLUMNS: u32 = 64;
    /// Granule count per column for the wide index fixture.
    const GRANULES_PER_COL: usize = 256;
    /// Number of repeated scans measured per lookup branch.
    const REPEATED_SCANS: usize = 8;

    /// Constructs the shared prepared-index budget fixture.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction fails or the wide index is `<= 1 MiB`.
    fn new() -> Self {
        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let schema = projection_schema();
        let batch = exact_stats_batch(&schema, &[Some(10), Some(20)], &[1_000, 2_000]);
        let (dir, objects, base_snapshot) = sealed_fixture(&[(tenant_a, batch)]);
        let data_file = &base_snapshot.data_files[0];
        let location = data_file.data_file_path.clone();
        let size_bytes = usize::try_from(data_file.file_size_in_bytes).expect("size fits usize");
        let record_count = data_file.record_count;
        let rel_path = objects.relativize(&location).expect("relativize location");
        let snapshot = attach_fixture_sort_order(base_snapshot, &location);
        let hot_file = HotFileSource {
            location,
            size_bytes,
            row_count: Some(record_count),
            event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
        };
        let index_retained_bytes =
            build_wide_prepared_index(Self::NUM_COLUMNS, Self::GRANULES_PER_COL).retained_bytes();
        assert!(
            index_retained_bytes > 1024 * 1024,
            "fixture PreparedFileIndex must be realistic multi-granule scale (>1 MiB), got {index_retained_bytes}"
        );
        let key_a = PreparedIndexKey {
            tenant_id: tenant_a,
            object: ObjectIdentity::from_path(&rel_path, None),
        };
        Self {
            _dir: dir,
            schema,
            objects,
            snapshot,
            hot_file,
            rel_path,
            tenant_a,
            tenant_b,
            key_a,
            index_retained_bytes,
        }
    }

    /// Builds a single scan plan bound to `tenant` over `self.hot_file`.
    ///
    /// # Panics
    ///
    /// Panics if `hot_file_scan_with_statistics` fails.
    fn build_scan(&self, tenant: DataTenantId) -> Arc<dyn ExecutionPlan> {
        let hot_objects = HotObjects::Warehouse(Arc::clone(&self.objects));
        let options = Arc::new(ConfigOptions::default());
        let source: Arc<dyn FileSource> = Arc::new(ParquetSource::new(Arc::clone(&self.schema)));
        hot_file_scan_with_statistics(
            source,
            vec![self.hot_file.clone()],
            &hot_objects,
            &self.schema,
            None,
            &options,
            (
                Some(1),
                None,
                Some(self.snapshot.as_ref()),
                Some(tenant),
                &[],
            ),
        )
        .expect("hot_file_scan_with_statistics")
    }

    /// Admits a fresh wide `PreparedFileIndex` for `tenant_a` into
    /// `immutable_file_cache` and returns its charged entry.
    ///
    /// # Panics
    ///
    /// Panics if the index is not admitted as `CacheOutcome::Cached`.
    fn admit_wide_index(&self) -> Arc<crate::storage::file_cache::ChargedEntry<PreparedFileIndex>> {
        let file_cache = self
            .objects
            .storage()
            .immutable_file_cache()
            .expect("test storage must enable immutable_file_cache");
        let outcome = file_cache
            .get_or_insert_prepared_index::<std::convert::Infallible>(
                self.key_a,
                self.index_retained_bytes,
                || {
                    Ok(build_wide_prepared_index(
                        Self::NUM_COLUMNS,
                        Self::GRANULES_PER_COL,
                    ))
                },
            )
            .expect("admit wide PreparedFileIndex");
        match outcome {
            crate::storage::file_cache::CacheOutcome::Cached(entry) => entry,
            crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                panic!("wide PreparedFileIndex must be admitted into ImmutableFileCache");
            }
        }
    }

    /// Verifies Branch 2 (`immutable_file_cache` fallback): pointer-identical
    /// sharing, zero deep copies, tenant isolation, and metadata-resource
    /// charge retention across eviction until the final borrower drops.
    ///
    /// # Panics
    ///
    /// Panics if any sharing, allocation, tenant-isolation, or memory-charge
    /// invariant fails.
    fn assert_file_cache_branch_and_eviction(&self) {
        let storage = self.objects.storage();
        let metadata_cache = storage.metadata_cache().expect("metadata_cache");
        let file_cache = storage
            .immutable_file_cache()
            .expect("immutable_file_cache");
        let metadata_resources = storage.metadata_resources().expect("metadata_resources");

        let charged_entry = self.admit_wide_index();
        let expected_index_charge =
            u64::try_from(charged_entry.retained_bytes()).expect("charge fits u64");
        assert!(
            charged_entry.is_reserved(),
            "admitted PreparedFileIndex must hold an active OracleMetadataResources reservation"
        );
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            expected_index_charge,
            "OracleMetadataResources must reflect the admitted PreparedFileIndex charge"
        );
        assert!(
            crate::vortex_scan::try_get_cached_vortex_file(
                metadata_cache,
                &self.rel_path,
                self.tenant_a,
                u64::try_from(self.hot_file.size_bytes).expect("size u64"),
            )
            .is_none(),
            "metadata_cache must be empty before testing immutable_file_cache branch"
        );

        let (mut branch2_plans, branch2_allocs) =
            crate::fused::test_support::count_thread_allocation_stats(|| {
                (0..Self::REPEATED_SCANS)
                    .map(|_| self.build_scan(self.tenant_a))
                    .collect::<Vec<_>>()
            });
        assert_shared_prepared_index_plans(
            &branch2_plans,
            charged_entry.value(),
            "immutable_file_cache branch",
        );
        assert!(
            branch2_allocs.allocated_bytes < self.index_retained_bytes / 4,
            "immutable_file_cache branch must perform 0 PreparedFileIndex deep copies across {} scans: allocated={} vs single_index={}",
            Self::REPEATED_SCANS,
            branch2_allocs.allocated_bytes,
            self.index_retained_bytes
        );

        let tenant_b_plan = self.build_scan(self.tenant_b);
        assert!(
            extract_single_sort_evidence(&tenant_b_plan)
                .prepared_index
                .is_none(),
            "tenant_b must not resolve tenant_a's PreparedFileIndex via immutable_file_cache"
        );
        drop(tenant_b_plan);

        let final_borrower = branch2_plans.pop().expect("at least one plan");
        drop(branch2_plans);
        drop(charged_entry);
        file_cache.clear();
        assert!(
            file_cache.get_prepared_index(&self.key_a).is_none(),
            "PreparedFileIndex must be evicted from ImmutableFileCache"
        );
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            expected_index_charge,
            "OracleMetadataResources charge must survive cache eviction while a scan plan retains PartSortEvidence"
        );
        drop(final_borrower);
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            0,
            "OracleMetadataResources charge must return to 0 once the final scan borrower drops"
        );
    }

    /// Verifies Branch 1 (`metadata_cache` hit) in isolation after clearing
    /// `immutable_file_cache`: pointer-identical sharing, zero deep copies,
    /// and strict tenant isolation.
    ///
    /// # Panics
    ///
    /// Panics if warming `metadata_cache`, pointer sharing, allocation bounds,
    /// or tenant isolation fails.
    async fn assert_metadata_cache_branch(&self) {
        let storage = self.objects.storage();
        let metadata_cache = storage.metadata_cache().expect("metadata_cache");
        let file_cache = storage
            .immutable_file_cache()
            .expect("immutable_file_cache");

        let charged_entry_b1 = self.admit_wide_index();
        crate::vortex_scan::open_cached_vortex_file(
            storage.objects(),
            metadata_cache,
            storage.data_cache(),
            storage.metadata_resources(),
            self.tenant_a,
            self.rel_path.clone(),
            u64::try_from(self.hot_file.size_bytes).expect("size u64"),
        )
        .await
        .expect("warm metadata_cache with tenant_a's opened Vortex file");

        let cached_opened = crate::vortex_scan::try_get_cached_vortex_file(
            metadata_cache,
            &self.rel_path,
            self.tenant_a,
            u64::try_from(self.hot_file.size_bytes).expect("size u64"),
        )
        .expect("metadata_cache must hold opened Vortex file for tenant_a");
        cached_opened.attach_prepared_index(Arc::clone(&charged_entry_b1));
        assert!(
            std::ptr::eq(
                cached_opened
                    .prepared_index()
                    .expect("attached prepared index")
                    .value(),
                charged_entry_b1.value(),
            ),
            "metadata_cache entry must point to the exact charged PreparedFileIndex"
        );
        drop(cached_opened);

        file_cache.clear();
        assert!(
            file_cache.get_prepared_index(&self.key_a).is_none(),
            "immutable_file_cache must be empty before testing metadata_cache branch"
        );
        let (branch1_plans, branch1_allocs) =
            crate::fused::test_support::count_thread_allocation_stats(|| {
                (0..Self::REPEATED_SCANS)
                    .map(|_| self.build_scan(self.tenant_a))
                    .collect::<Vec<_>>()
            });
        assert_shared_prepared_index_plans(
            &branch1_plans,
            charged_entry_b1.value(),
            "metadata_cache branch",
        );
        assert!(
            branch1_allocs.allocated_bytes < self.index_retained_bytes / 4,
            "metadata_cache branch must perform 0 PreparedFileIndex deep copies across {} scans: allocated={} vs single_index={}",
            Self::REPEATED_SCANS,
            branch1_allocs.allocated_bytes,
            self.index_retained_bytes
        );

        let tenant_b_plan = self.build_scan(self.tenant_b);
        assert!(
            extract_single_sort_evidence(&tenant_b_plan)
                .prepared_index
                .is_none(),
            "tenant_b must not resolve tenant_a's PreparedFileIndex via metadata_cache"
        );
    }
}

/// Repeated scan plan construction across BOTH `metadata_cache` and
/// `immutable_file_cache` lookup branches shares the exact pool-charged
/// [`crate::storage::file_cache::PreparedFileIndex`] backing with zero
/// granule-vector copies, preserves its `OracleMetadataResources` charge
/// across cache eviction until the final scan borrower drops, and isolates
/// prepared indexes strictly by tenant.
///
/// # Panics
///
/// Panics if fixture setup fails or any pointer-identity, allocation,
/// memory-charge, or tenant-isolation invariant is violated.
#[tokio::test]
async fn prepared_index_shared_owner_budget() {
    let harness = PreparedIndexBudgetHarness::new();
    harness.assert_file_cache_branch_and_eviction();
    harness.assert_metadata_cache_branch().await;
}
