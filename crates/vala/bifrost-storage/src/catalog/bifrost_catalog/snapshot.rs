//! Node-wide cache of validated, immutable pinned Iceberg snapshots.
//!
//! Every cached snapshot holds its own metadata-memory reservation, so
//! eviction never releases bytes a live borrower still retains.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use iceberg::io::object_cache::ObjectCache;
use iceberg::table::Table;
use uuid::Uuid;
use wyrd_spec::DataTenantId;

use super::priming::DocumentCharge;
use super::{PinnedIcebergFile, PrimingLease, TableUid, digest_strings};
use crate::catalog::TenantTableBinding;
use crate::catalog::error::BifrostCatalogError;

/// One cached immutable Iceberg data file from a pinned snapshot.
#[derive(Debug, Clone)]
pub struct CachedSnapshotDataFile {
    /// Raw Iceberg data-file path (as stored in the manifest, passed to
    /// `BifrostObjectStore::relativize` by Oracle scans).
    pub data_file_path: String,
    /// Exact object byte size.
    pub file_size_in_bytes: u64,
    /// Exact record count.
    pub record_count: u64,
    /// Typed column lower bounds keyed by Iceberg field ID.
    pub lower_bounds: std::collections::HashMap<i32, iceberg::spec::Datum>,
    /// Typed column upper bounds keyed by Iceberg field ID.
    pub upper_bounds: std::collections::HashMap<i32, iceberg::spec::Datum>,
    /// Null value counts keyed by Iceberg field ID.
    pub null_value_counts: std::collections::HashMap<i32, u64>,
    /// NaN value counts keyed by Iceberg field ID.
    pub nan_value_counts: std::collections::HashMap<i32, u64>,
}

/// Byte ceiling for the node-wide validated snapshot cache.
pub(super) const SNAPSHOT_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Immutable Iceberg snapshot metadata cached per
/// `(tenant, table_uid, metadata_location, snapshot_id)`.
#[derive(Debug)]
pub struct CachedPinnedSnapshot {
    /// Current snapshot identity, when the table has committed data.
    pub(crate) snapshot_id: Option<i64>,
    /// Validated Forge publication operation recorded by the current snapshot.
    pub(crate) forge_publication_operation_id: Option<Uuid>,
    /// Canonical paths used to exclude hot-manifest overlap.
    pub(crate) file_paths: Arc<BTreeSet<String>>,
    /// Ordered immutable file metadata for Oracle planning and estimation.
    pub(crate) files: Arc<Vec<PinnedIcebergFile>>,
    /// Checked sum of immutable object bytes.
    pub(crate) estimated_bytes: u64,
    /// Stable SHA-256 digest of the snapshot id and canonical file paths.
    pub(crate) snapshot_digest: String,
    /// Live data files with column bounds for synchronous Oracle pruning.
    pub data_files: Vec<CachedSnapshotDataFile>,
    /// Table sort orders indexed by Iceberg `order_id` for Option-A per-part
    /// sort metadata resolution without assuming globally disjoint parts.
    pub sort_orders: HashMap<i64, iceberg::spec::SortOrder>,
    /// Per-file Iceberg `sort_order_id` keyed by `CachedSnapshotDataFile::data_file_path`.
    ///
    /// Stored beside `data_files` so every pinned part retains its own stamped
    /// sort order independently of sibling parts in the same snapshot.
    pub file_sort_order_ids: HashMap<String, i32>,
    /// Whether any live data file in the snapshot carried encryption key metadata.
    pub has_key_metadata: bool,
    /// Whether any manifest in the snapshot carried delete files.
    pub has_deletes: bool,
    /// Cached immutable Iceberg read table bound to this snapshot's metadata
    /// and the node-wide manifest cache, avoiding per-query `Table::builder()`
    /// reconstruction on snapshot cache hits. `None` only in unit-test fixtures.
    pub(crate) iceberg_table: Option<Table>,
    /// Shared process-ledger ownership held for the lifetime of this cached snapshot.
    pub(super) reservation: Option<crate::resources::MetadataReservation>,
    /// Charge of the metadata document [`Self::iceberg_table`] keeps in memory,
    /// held here so it outlives that document's own cache entry.
    pub(super) _document: DocumentCharge,
}

impl CachedPinnedSnapshot {
    /// Collects and validates the immutable files of one current Iceberg
    /// snapshot, reading its manifests through `cache`.
    ///
    /// A query passes the table's shared cache, so any fallback `plan_files`
    /// reuses the decoded manifests; boot priming passes a disabled one, so a
    /// snapshot it then discards leaves nothing resident. The snapshot holds
    /// `document`, the charge of `iceberg_table`'s metadata, while it lives.
    ///
    /// # Errors
    ///
    /// Returns a catalog error when manifests cannot be read, a path escapes the
    /// tenant binding, file metadata conflicts, or byte accounting overflows.
    pub(super) async fn pin(
        iceberg_table: &Table,
        cache: &ObjectCache,
        binding: &TenantTableBinding,
        document: DocumentCharge,
    ) -> Result<Self, BifrostCatalogError> {
        let snapshot_id = iceberg_table.metadata().current_snapshot_id();
        let mut file_paths = BTreeSet::new();
        let mut files = BTreeMap::new();
        let mut data_files = Vec::new();
        let sort_orders: HashMap<i64, iceberg::spec::SortOrder> = iceberg_table
            .metadata()
            .sort_orders_iter()
            .map(|order| (order.order_id, (**order).clone()))
            .collect();
        let mut file_sort_order_ids = HashMap::new();
        let mut estimated_bytes = 0_u64;
        let mut has_key_metadata = false;
        let mut has_deletes = false;
        // A table with no committed snapshot pins no files; its digest covers
        // only the snapshot id, exactly as the general formula below does.
        let current = iceberg_table.metadata().current_snapshot();
        let forge_publication_operation_id = current
            .map(forge_publication_operation_id)
            .transpose()?
            .flatten();
        let manifests = match current {
            Some(snapshot) => Some(
                cache
                    .get_manifest_list(snapshot, &iceberg_table.metadata_ref())
                    .await?,
            ),
            None => None,
        };
        for manifest_file in manifests.iter().flat_map(|list| list.entries()) {
            if manifest_file.content == iceberg::spec::ManifestContentType::Deletes {
                has_deletes = true;
            }
            let manifest = cache.get_manifest(manifest_file).await?;
            // The time column is the source of the manifest's own one time
            // partition field, resolved once per manifest, so a file is read
            // by the field it was actually partitioned on.
            let time_field_id =
                crate::catalog::TimeAxis::iceberg_field_id(manifest.metadata().partition_spec());
            for entry in manifest.entries().iter().filter(|entry| entry.is_alive()) {
                let df = entry.data_file();
                if df.key_metadata().is_some() {
                    has_key_metadata = true;
                }
                if df.content_type() != iceberg::spec::DataContentType::Data {
                    has_deletes = true;
                    continue;
                }
                let path = df.file_path().to_owned();
                let canonical = canonical_data_path(iceberg_table, binding, &path)?;
                estimated_bytes = estimated_bytes
                    .checked_add(df.file_size_in_bytes())
                    .ok_or_else(|| {
                        BifrostCatalogError::MetadataMismatch(
                            "sealed byte estimate overflow".to_owned(),
                        )
                    })?;
                let pinned =
                    PinnedIcebergFile::from_manifest_entry(canonical.clone(), df, time_field_id);
                if files
                    .insert(canonical.clone(), pinned.clone())
                    .is_some_and(|existing| existing != pinned)
                {
                    return Err(BifrostCatalogError::MetadataMismatch(
                        "pinned snapshot repeats a data path with conflicting metadata".to_owned(),
                    ));
                }
                file_paths.insert(canonical);
                if let Some(sort_order_id) = df.sort_order_id() {
                    file_sort_order_ids.insert(path.clone(), sort_order_id);
                }
                data_files.push(CachedSnapshotDataFile {
                    data_file_path: path,
                    file_size_in_bytes: df.file_size_in_bytes(),
                    record_count: df.record_count(),
                    lower_bounds: df.lower_bounds().clone(),
                    upper_bounds: df.upper_bounds().clone(),
                    null_value_counts: df.null_value_counts().clone(),
                    nan_value_counts: df.nan_value_counts().clone(),
                });
            }
        }
        let snapshot_digest = digest_strings(
            snapshot_id
                .map(|id| id.to_string())
                .into_iter()
                .chain(file_paths.iter().cloned()),
        );
        Ok(Self {
            snapshot_id,
            forge_publication_operation_id,
            file_paths: Arc::new(file_paths),
            files: Arc::new(files.into_values().collect()),
            estimated_bytes,
            snapshot_digest,
            data_files,
            sort_orders,
            file_sort_order_ids,
            has_key_metadata,
            has_deletes,
            iceberg_table: Some(iceberg_table.clone()),
            reservation: None,
            _document: document,
        })
    }

    /// Returns the retained bytes charged for this cached snapshot, or `0` when
    /// uncached.
    pub(super) fn charged_bytes(&self) -> usize {
        self.reservation
            .as_ref()
            .map_or(0, crate::resources::MetadataReservation::bytes)
    }

    /// Builds an empty uncached snapshot for focused tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn empty_for_test() -> Self {
        Self {
            snapshot_id: Some(1),
            forge_publication_operation_id: None,
            file_paths: Arc::new(BTreeSet::new()),
            files: Arc::new(Vec::new()),
            estimated_bytes: 0,
            snapshot_digest: "test-digest".to_owned(),
            data_files: Vec::new(),
            sort_orders: HashMap::new(),
            file_sort_order_ids: HashMap::new(),
            has_key_metadata: false,
            has_deletes: false,
            iceberg_table: None,
            reservation: None,
            _document: None,
        }
    }

    /// Returns the stamped Iceberg `sort_order_id` for `data_file_path`, if
    /// present on the manifest entry.
    #[must_use]
    pub(crate) fn sort_order_id_for_file(&self, data_file_path: &str) -> Option<i32> {
        self.file_sort_order_ids.get(data_file_path).copied()
    }

    /// Resolves the non-empty Iceberg [`iceberg::spec::SortOrder`] for
    /// `data_file_path`, returning `None` when the file carries no
    /// `sort_order_id`, is unsorted (`order_id == 0` or empty fields), or
    /// references an unknown/stale sort order ID.
    #[must_use]
    pub fn sort_order_for_file(&self, data_file_path: &str) -> Option<&iceberg::spec::SortOrder> {
        let sort_order_id = self.sort_order_id_for_file(data_file_path)?;
        if sort_order_id == 0 {
            return None;
        }
        let order = self.sort_orders.get(&i64::from(sort_order_id))?;
        if order.fields.is_empty() {
            return None;
        }
        Some(order)
    }

    /// Estimates the retained heap bytes of this snapshot entry for ledger
    /// admission and cache weighing.
    fn estimate_retained_bytes(&self, key_location_bytes: usize) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            .saturating_add(key_location_bytes)
            .saturating_add(self.snapshot_digest.capacity());
        for path in self.file_paths.iter() {
            bytes = bytes.saturating_add(std::mem::size_of::<String>() + path.capacity());
        }
        for file in self.files.iter() {
            bytes = bytes.saturating_add(
                std::mem::size_of::<PinnedIcebergFile>() + file.file_path.capacity(),
            );
        }
        for df in &self.data_files {
            bytes = bytes.saturating_add(
                std::mem::size_of::<CachedSnapshotDataFile>()
                    + df.data_file_path.capacity()
                    + df.lower_bounds.capacity().saturating_mul(64)
                    + df.upper_bounds.capacity().saturating_mul(64)
                    + df.null_value_counts.capacity().saturating_mul(16)
                    + df.nan_value_counts.capacity().saturating_mul(16),
            );
        }
        for order in self.sort_orders.values() {
            bytes = bytes.saturating_add(
                std::mem::size_of::<iceberg::spec::SortOrder>()
                    + order
                        .fields
                        .capacity()
                        .saturating_mul(std::mem::size_of::<iceberg::spec::SortField>()),
            );
        }
        for path in self.file_sort_order_ids.keys() {
            bytes = bytes.saturating_add(
                std::mem::size_of::<String>() + path.capacity() + std::mem::size_of::<i32>(),
            );
        }
        bytes.max(1)
    }
}

/// Cache key for immutable pinned Iceberg snapshots.
pub(super) type SnapshotCacheKey = (DataTenantId, TableUid, String, Option<i64>);

/// Ledger-admitted cache of immutable pinned Iceberg snapshots.
///
/// Each cached entry reserves its estimated retained bytes against the shared
/// [`OracleMetadataResources`] root and keeps that [`MetadataReservation`] on
/// the shared `Arc<CachedPinnedSnapshot>` so eviction never releases charges
/// while a borrower still holds the snapshot. When no issuer is configured,
/// admission refuses, or the cache is retired, the snapshot is returned
/// uncached without failing the query.
#[derive(Clone)]
pub(super) struct SnapshotCache {
    /// Cached snapshots weighed by their charged retained bytes.
    pub(super) entries: mini_moka::sync::Cache<SnapshotCacheKey, Arc<CachedPinnedSnapshot>>,
    /// Shared Oracle metadata-memory issuer; `None` disables caching.
    pub(super) resources: Option<crate::resources::OracleMetadataResources>,
    /// Set once by [`Self::retire`] at Oracle shutdown; shared by every clone
    /// so no clone caches (or charges) a snapshot afterwards.
    retired: Arc<std::sync::atomic::AtomicBool>,
}

impl SnapshotCache {
    /// Builds an empty snapshot cache bounded by `limit_bytes` and charged to
    /// `resources` when present.
    pub(super) fn new(
        limit_bytes: u64,
        resources: Option<crate::resources::OracleMetadataResources>,
    ) -> Self {
        let entries = mini_moka::sync::Cache::builder()
            .max_capacity(limit_bytes)
            .weigher(|_, snapshot: &Arc<CachedPinnedSnapshot>| {
                u32::try_from(snapshot.charged_bytes()).unwrap_or(u32::MAX)
            })
            .build();
        Self {
            entries,
            resources,
            retired: Arc::default(),
        }
    }

    /// Retires the cache for Oracle shutdown settlement: drops every cached
    /// entry now, so each [`MetadataReservation`] releases once its last
    /// borrower drops, and makes every later [`Self::insert`] return uncached.
    ///
    /// Entries are invalidated by key and then synced, since mini-moka's
    /// `invalidate_all` only marks entries stale and frees them lazily.
    pub(super) fn retire(&self) {
        use mini_moka::sync::ConcurrentCacheExt as _;
        self.retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let keys: Vec<SnapshotCacheKey> = self.entries.iter().map(|e| e.key().clone()).collect();
        for key in &keys {
            self.entries.invalidate(key);
        }
        self.entries.sync();
    }

    /// Returns a cached snapshot for `key`, if present.
    pub(super) fn get(&self, key: &SnapshotCacheKey) -> Option<Arc<CachedPinnedSnapshot>> {
        self.entries.get(key)
    }

    /// Reserves retained bytes and inserts `snapshot` under `key`, or returns
    /// it uncached when no ledger issuer is configured, admission refuses, the
    /// cache is retired, or `lease` no longer admits it. An uncached snapshot
    /// holds no reservation, so [`CachedPinnedSnapshot::charged_bytes`] tells
    /// the two apart.
    ///
    /// An insert racing [`Self::retire`] re-checks the flag after inserting
    /// and invalidates its own entry, so retirement leaves nothing cached.
    pub(super) fn insert(
        &self,
        key: SnapshotCacheKey,
        mut snapshot: CachedPinnedSnapshot,
        lease: Option<&PrimingLease>,
    ) -> Arc<CachedPinnedSnapshot> {
        let retired = || self.retired.load(std::sync::atomic::Ordering::SeqCst);
        let Some(resources) = self.resources.as_ref().filter(|_| !retired()) else {
            return Arc::new(snapshot);
        };
        let bytes = snapshot.estimate_retained_bytes(key.2.len());
        let Ok(reservation) = resources.try_reserve_metadata(bytes) else {
            return Arc::new(snapshot);
        };
        snapshot.reservation = Some(reservation);
        let mut shared = Arc::new(snapshot);
        let published = PrimingLease::publish_through(lease, bytes, || {
            self.entries.insert(key.clone(), Arc::clone(&shared));
            Some(())
        });
        if published.is_none()
            && let Some(refused) = Arc::get_mut(&mut shared)
        {
            refused.reservation = None;
        }
        if retired() {
            self.entries.invalidate(&key);
        }
        shared
    }
}

/// Reads the Forge publication operation a snapshot summary records, if any.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when the recorded
/// `forge.operation_id` is not a UUID.
fn forge_publication_operation_id(
    snapshot: &iceberg::spec::SnapshotRef,
) -> Result<Option<Uuid>, BifrostCatalogError> {
    snapshot
        .summary()
        .additional_properties
        .get("forge.operation_id")
        .map(|value| {
            Uuid::parse_str(value).map_err(|_| {
                BifrostCatalogError::MetadataMismatch(
                    "current snapshot has malformed forge.operation_id".to_owned(),
                )
            })
        })
        .transpose()
}

/// Rewrites a manifest data-file `path` under the table location onto the
/// binding's tenant-qualified object prefix, and proves the result stays
/// inside the tenant/table binding.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when the canonical path
/// falls outside the binding.
fn canonical_data_path(
    iceberg_table: &Table,
    binding: &TenantTableBinding,
    path: &str,
) -> Result<String, BifrostCatalogError> {
    let canonical = path
        .strip_prefix(iceberg_table.metadata().location())
        .and_then(|suffix| suffix.strip_prefix('/'))
        .map_or_else(
            || path.to_owned(),
            |suffix| format!("{}/{suffix}", binding.object_prefix),
        );
    if binding.validate_object_path(&canonical).is_none() {
        return Err(BifrostCatalogError::MetadataMismatch(
            "pinned snapshot contains a path outside the tenant/table binding".to_owned(),
        ));
    }
    Ok(canonical)
}
