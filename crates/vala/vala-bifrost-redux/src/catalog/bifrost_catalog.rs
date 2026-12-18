//! Redux-owned tenant-qualified Bifrost catalog.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use arrow::datatypes::{Field, Schema, SchemaRef};
use iceberg::io::object_cache::ObjectCache;
use iceberg::io::{FileIO, FileIOBuilder};
use iceberg::spec::{self, FormatVersion, TableMetadata, TableMetadataRef, TableProperties};
use iceberg::table::Table;
use iceberg::{Catalog as _, Error as IcebergError, TableCreation, TableIdent};
use iceberg_catalog_sql::SqlCatalog;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use vala_sql::ValaPostgres;
use vala_sql::queries::file_list::HotFileCut;
use vala_sql::queries::oracle_reader_authority::{CutTableRef, OracleTableCuts, TableCut};
use vala_sql::row_types::file_list::HotFileRow;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::vala::api::{
    BifrostTableDescription, BifrostTableEntry, CompactionTypeWire, PhysicalLayoutWire,
    RegisterOutcome, RegisterTableResponse,
};
use wyrd_spec::vala::ids::TableVersion;

use crate::catalog::cut_cache::{CUT_CHANNEL, CutCache, ListenedCache};
use crate::catalog::error::BifrostCatalogError;
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_sql;
use crate::catalog::layout::PhysicalLayout;
use iceberg::io::StorageFactory;

use crate::catalog::iceberg_storage::{BifrostIcebergStorage, BifrostIcebergStorageFactory};
use crate::catalog::storage::{iceberg_catalog_properties, warehouse_uri};
use crate::catalog::wire::{
    described_fields_from_stored_schema, entry_from_row, layout_wire_from_row,
    reject_reserved_field_names,
};
use crate::catalog::{TableAlteration, TableRef, TenantTableBinding};
use crate::forge::{COMPACTION_TYPE_PROPERTY, ForgeCompactionType};
use crate::namespaces::BifrostNamespace;
use crate::schema::SchemaFingerprint;
use crate::storage::BifrostStorage;
use crate::tables::{BuiltinTableDefinition, builtin_table};
use iceberg_datafusion::IcebergStaticTableProvider;

/// Precomputed SHA-256 hex digest of an empty hot-file manifest, identical to
/// `digest_strings(std::iter::empty())`.
const EMPTY_HOT_MANIFEST_DIGEST: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Hashes an ordered metadata identity projection for immutable cut auditing.
fn digest_strings(values: impl IntoIterator<Item = String>) -> String {
    let mut digest = Sha256::new();
    for value in values {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    hex::encode(digest.finalize())
}

/// Opaque 16-byte table identity stored in `vala.bifrost_tables`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TableUid([u8; 16]);

impl TableUid {
    /// Mints a fresh time-ordered identity for a table being registered.
    ///
    /// A version-7 UUID keeps newly registered table ids roughly insertion-ordered in
    /// `vala.bifrost_tables`; the identity is opaque to every other reader.
    fn new_v7() -> Self {
        Self(*Uuid::now_v7().as_bytes())
    }

    fn from_row(bytes: &[u8], table: &str) -> Result<Self, BifrostCatalogError> {
        bytes.try_into().map(Self).map_err(|_| {
            BifrostCatalogError::MetadataMismatch(format!("table_uid length mismatch for {table}"))
        })
    }

    /// Borrow the stable 16-byte representation.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Wraps a stable 16-byte identity already issued by the catalog.
    ///
    /// Used where a registered UID crosses a boundary as raw bytes, such as a
    /// Scribe test double answering Gate's destination resolution.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

/// What one locked registration decided.
///
/// Built-in provisioning needs only the uid; a caller registration answers
/// with all three, so the outcome and fingerprint come from the transaction
/// that decided them rather than from a separate pre-check.
struct Registration {
    /// The registered table's uid, new or existing.
    table_uid: TableUid,
    /// Whether this call created the table or matched an existing one.
    outcome: RegisterOutcome,
    /// The stored user-schema fingerprint the registration was compared on.
    fingerprint: SchemaFingerprint,
    /// The physical table's current version, `1` for a table this call created.
    table_version: TableVersion,
}

/// Inputs for one tenant-qualified physical table registration.
pub struct CreateTableRequest {
    /// Tenant-free logical table identity.
    pub table: TableRef,
    /// User fields before Redux appends server-owned columns.
    pub user_fields: Vec<Field>,
    /// Authenticated organization that owns the registration and physical table.
    pub tenant: DataTenantId,
    /// Verified subject and actor registering the table, stored once on its
    /// control row.
    pub attribution: Attribution,
    /// Optional caller-declared physical layout.
    ///
    /// `None` means "no declaration": the catalog resolves the canonical
    /// default layout. `Some` is canonicalized and validated against the
    /// complete physical schema before any durable mutation.
    pub physical_layout: Option<PhysicalLayoutWire>,
}

/// Immutable metadata cut for one tenant-qualified sealed table.
#[derive(Debug)]
pub struct PinnedSealedTable {
    /// Authenticated tenant/table binding.
    pub binding: TenantTableBinding,
    /// Durable registered table UID, which is this table's protection identity.
    ///
    /// Reader protection is keyed by the registered UID rather than by the
    /// namespace and name it happens to be reachable under, so the cut carries
    /// the UID it was resolved from instead of letting a later consumer
    /// reconstruct one.
    pub table_uid: TableUid,
    /// Iceberg table metadata loaded once for this cut.
    pub iceberg_table: Table,
    /// Exact current snapshot identity selected from the immutable table metadata.
    pub snapshot_id: Option<i64>,
    /// Stable digest of the selected snapshot identity and live data-file set.
    pub snapshot_digest: String,
    /// Canonical live data-file identities in the pinned Iceberg snapshot.
    pub iceberg_file_paths: Arc<BTreeSet<String>>,
    /// Ordered immutable data-file work from the pinned Iceberg snapshot.
    pub iceberg_files: Arc<Vec<PinnedIcebergFile>>,
    /// Cached immutable snapshot file metadata and column bounds for
    /// synchronous in-memory file pruning in Oracle.
    pub(crate) cached_snapshot: Arc<CachedPinnedSnapshot>,
    /// Ordered tenant hot rows absent from the exact pinned snapshot manifest.
    pub hot_files: Vec<HotFileRow>,
    /// Stable digest of the ordered, post-subtraction hot manifest.
    pub hot_manifest_digest: String,
    /// Bounded sealed-byte estimate used by Oracle classification.
    pub estimated_bytes: u64,
    /// The table's publication revision per Scribe node, read in the same
    /// statement snapshot as `hot_files`; a node absent here has revision 0.
    ///
    /// Oracle compares it with the revision each Scribe reports with its live
    /// capture and keeps the selection only when no Scribe reports more.
    pub publication_revisions: std::collections::HashMap<uuid::Uuid, i64>,
}

/// Immutable file metadata retained from one pinned Iceberg manifest entry.
///
/// The committed manifest entry is the authority for a compacted or
/// Forge-rewritten object: `vala.file_list` never receives a rewrite output, so
/// a matching row is normal to be absent and is never required to establish
/// this file's size, row count, or event-time interval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedIcebergFile {
    /// Canonical tenant-qualified object path.
    pub file_path: String,
    /// Exact object byte size from the pinned manifest.
    pub file_size: u64,
    /// Exact record count from the pinned manifest.
    pub row_count: u64,
    /// Normalized time-column interval decoded from the manifest entry's typed
    /// lower/upper bounds, or the exact reason the file must be retained.
    pub event_time: EventTimeStatistics,
}

impl PinnedIcebergFile {
    /// Projects one pinned manifest entry into immutable pruning statistics.
    ///
    /// `time_field_id` is the time column's field identity: the source of the
    /// one time partition field of the manifest's *own* partition spec, not of
    /// the current table metadata, so a file written under an older spec is
    /// read by the field it was partitioned on. `None` means that spec has no
    /// time partition field, which is a missing-bounds fail-open rather than
    /// an error.
    ///
    /// Decoding never fails the pin. Every defect normalizes into
    /// [`EventTimeStatistics::Unusable`] so the file is retained and executed
    /// through the residual predicate and footer tenant proof.
    #[must_use]
    fn from_manifest_entry(
        file_path: String,
        data_file: &iceberg::spec::DataFile,
        time_field_id: Option<i32>,
    ) -> Self {
        let event_time = match time_field_id {
            None => EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            Some(field_id) => EventTimeStatistics::from_manifest_bounds(data_file, field_id),
        };
        Self {
            file_path,
            file_size: data_file.file_size_in_bytes(),
            row_count: data_file.record_count(),
            event_time,
        }
    }
}

/// One cached immutable Iceberg data file from a pinned snapshot.
#[derive(Debug, Clone)]
pub(crate) struct CachedSnapshotDataFile {
    /// Raw Iceberg data-file path (as stored in the manifest, passed to
    /// `BifrostObjectStore::relativize` by Oracle scans).
    pub(crate) data_file_path: String,
    /// Exact object byte size.
    pub(crate) file_size_in_bytes: u64,
    /// Exact record count.
    pub(crate) record_count: u64,
    /// Typed column lower bounds keyed by Iceberg field ID.
    pub(crate) lower_bounds: std::collections::HashMap<i32, iceberg::spec::Datum>,
    /// Typed column upper bounds keyed by Iceberg field ID.
    pub(crate) upper_bounds: std::collections::HashMap<i32, iceberg::spec::Datum>,
    /// Null value counts keyed by Iceberg field ID.
    pub(crate) null_value_counts: std::collections::HashMap<i32, u64>,
    /// NaN value counts keyed by Iceberg field ID.
    pub(crate) nan_value_counts: std::collections::HashMap<i32, u64>,
}

/// Byte ceiling for the node-wide validated snapshot cache.
const SNAPSHOT_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Immutable Iceberg snapshot metadata cached per
/// `(tenant, table_uid, metadata_location, snapshot_id)`.
#[derive(Debug)]
pub(crate) struct CachedPinnedSnapshot {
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
    pub(crate) data_files: Vec<CachedSnapshotDataFile>,
    /// Table sort orders indexed by Iceberg `order_id` for Option-A per-part
    /// sort metadata resolution without assuming globally disjoint parts.
    pub(crate) sort_orders: HashMap<i64, iceberg::spec::SortOrder>,
    /// Per-file Iceberg `sort_order_id` keyed by `CachedSnapshotDataFile::data_file_path`.
    ///
    /// Stored beside `data_files` so every pinned part retains its own stamped
    /// sort order independently of sibling parts in the same snapshot.
    pub(crate) file_sort_order_ids: HashMap<String, i32>,
    /// Whether any live data file in the snapshot carried encryption key metadata.
    pub(crate) has_key_metadata: bool,
    /// Whether any manifest in the snapshot carried delete files.
    pub(crate) has_deletes: bool,
    /// Cached immutable Iceberg read table bound to this snapshot's metadata
    /// and the node-wide manifest cache, avoiding per-query `Table::builder()`
    /// reconstruction on snapshot cache hits. `None` only in unit-test fixtures.
    pub(crate) iceberg_table: Option<Table>,
    /// Shared process-ledger ownership held for the lifetime of this cached snapshot.
    reservation: Option<crate::resources::MetadataReservation>,
}

impl CachedPinnedSnapshot {
    /// Returns the retained bytes charged for this cached snapshot, or `0` when
    /// uncached.
    fn charged_bytes(&self) -> usize {
        self.reservation
            .as_ref()
            .map_or(0, crate::resources::MetadataReservation::bytes)
    }

    /// Builds an empty uncached snapshot for focused tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn empty_for_test() -> Self {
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
    pub(crate) fn sort_order_for_file(
        &self,
        data_file_path: &str,
    ) -> Option<&iceberg::spec::SortOrder> {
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
type SnapshotCacheKey = (DataTenantId, TableUid, String, Option<i64>);

/// Ledger-admitted cache of immutable pinned Iceberg snapshots.
///
/// Each cached entry reserves its estimated retained bytes against the shared
/// [`OracleMetadataResources`] root and keeps that [`MetadataReservation`] on
/// the shared `Arc<CachedPinnedSnapshot>` so eviction never releases charges
/// while a borrower still holds the snapshot. When no issuer is configured,
/// admission refuses, or the cache is retired, the snapshot is returned
/// uncached without failing the query.
#[derive(Clone)]
struct SnapshotCache {
    /// Cached snapshots weighed by their charged retained bytes.
    entries: mini_moka::sync::Cache<SnapshotCacheKey, Arc<CachedPinnedSnapshot>>,
    /// Shared Oracle metadata-memory issuer; `None` disables caching.
    resources: Option<crate::resources::OracleMetadataResources>,
    /// Set once by [`Self::retire`] at Oracle shutdown; shared by every clone
    /// so no clone caches (or charges) a snapshot afterwards.
    retired: Arc<std::sync::atomic::AtomicBool>,
}

impl SnapshotCache {
    /// Builds an empty snapshot cache bounded by `limit_bytes` and charged to
    /// `resources` when present.
    fn new(limit_bytes: u64, resources: Option<crate::resources::OracleMetadataResources>) -> Self {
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
    fn retire(&self) {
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
    fn get(&self, key: &SnapshotCacheKey) -> Option<Arc<CachedPinnedSnapshot>> {
        self.entries.get(key)
    }

    /// Reserves retained bytes and inserts `snapshot` under `key`, or returns
    /// it uncached when no ledger issuer is configured, admission refuses, or
    /// the cache is retired.
    ///
    /// An insert racing [`Self::retire`] re-checks the flag after inserting
    /// and invalidates its own entry, so retirement leaves nothing cached.
    fn insert(
        &self,
        key: SnapshotCacheKey,
        mut snapshot: CachedPinnedSnapshot,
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
        let shared = Arc::new(snapshot);
        self.entries.insert(key.clone(), Arc::clone(&shared));
        if retired() {
            self.entries.invalidate(&key);
        }
        shared
    }
}

/// One registration row's immutable facts, as the node caches them.
///
/// Filled by a single control-row read; every per-frame write resolution and
/// per-query table resolution answers from it afterwards.
#[derive(Clone)]
struct CachedRegistration {
    /// UID minted once at registration.
    table_uid: TableUid,
    /// Registered user-schema fingerprint.
    fingerprint: SchemaFingerprint,
    /// Canonical physical layout stored on the row.
    layout: PhysicalLayoutWire,
}

/// Redux catalog shared by Gate, Forge, Oracle, and server catalog routes.
#[derive(Clone)]
pub struct BifrostCatalog {
    /// The one Iceberg SQL catalog every registration and load goes through.
    catalog: Arc<SqlCatalog>,
    postgres: ValaPostgres,
    warehouse: String,
    file_io: FileIO,
    /// The node's storage owner bound to this warehouse, which `DataFusion`'s
    /// Parquet scan and Iceberg's footer loads read every Oracle object through.
    objects: Arc<BifrostIcebergStorage>,
    /// Node-wide decoded manifest and manifest-list cache shared by every
    /// read table, so the snapshot pin and `plan_files` decode
    /// each immutable manifest once per node instead of once per consumer per
    /// query. Seeded lazily because iceberg only builds a cache with a table.
    manifest_cache: Arc<std::sync::OnceLock<Arc<ObjectCache>>>,
    /// Node-wide parsed Iceberg metadata documents, keyed by their location.
    ///
    /// Every commit writes a new `<version>-<uuid>.metadata.json` and moves
    /// the catalog pointer to it, so a location's document never changes and
    /// needs no invalidation: a publication is seen because the active cut
    /// returns the new location. Concurrent misses on one location each read
    /// it once; nothing waits on another query's read.
    metadata_cache: mini_moka::sync::Cache<String, TableMetadataRef>,
    /// Node-wide validated snapshot file lists and digests, keyed by
    /// `(tenant, table_uid, metadata_location, snapshot_id)` and charged to
    /// the shared Oracle metadata-memory root.
    snapshot_cache: SnapshotCache,
    /// Registrations and current definitions this node has already read, by
    /// tenant and table name, served and filled only while [`Self::watch_cuts`]
    /// is listening.
    ///
    /// A registration's UID is minted once and `(tenant, fqn)` is unique; its
    /// fingerprint and layout change only with a new table version. The
    /// current definition is what new admission binds: its schema is the
    /// field-id authority Scribe stamps into every Parquet object. A
    /// definition-change notification or
    /// [`BifrostCatalog::evict_current_definition`] drops both entries and
    /// fences any load already in flight, so an older read cannot refill
    /// them; batches already accepted are unaffected because each carries its
    /// own version. Only found rows are cached, so a table registered later is
    /// still seen on its first lookup. Grows with registered tables, never
    /// with writes or queries.
    current: Arc<ListenedCache<CurrentEntries>>,
    /// Node-local Oracle cut cache, served only while [`Self::watch_cuts`]
    /// is listening for invalidations.
    cut_cache: Arc<CutCache>,
    /// Deployment Forge file target a new table's version-1 definition stores
    /// when its registration declares none.
    default_target_file_size_bytes: u64,
}

/// The registrations and current definitions a node has loaded, keyed by
/// tenant and table name.
#[derive(Default)]
struct CurrentEntries {
    /// Immutable registration facts per table version.
    registrations: HashMap<(DataTenantId, String), CachedRegistration>,
    /// Current table definitions.
    definitions: HashMap<(DataTenantId, String), Arc<TableDefinition>>,
}

/// The complete definition one table version declares.
///
/// Rebuilt from that version's native Iceberg metadata, so every batch bound
/// to the version is admitted, sealed, recovered, and published under the
/// same schema, spec, sort order, and Bloom set.
#[derive(Debug)]
pub struct TableDefinition {
    /// Version this definition belongs to.
    pub table_version: TableVersion,
    /// Default partition-spec id the version partitions under.
    pub spec_id: i32,
    /// Default sort-order id the version writes under.
    pub sort_order_id: i32,
    /// The version's Iceberg schema, the field-id authority Scribe stamps.
    pub schema: Arc<spec::Schema>,
    /// Layout the version declares.
    pub layout: PhysicalLayout,
    /// Partition scheme the version plans slices under, bound to the version.
    pub partition_scheme: crate::catalog::PartitionScheme,
}

impl TableDefinition {
    /// Rebuilds the definition one metadata document declares.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::MetadataMismatch`] when the document has
    /// no canonical version, its sort-order id leaves the `i32` domain, or its
    /// layout or partition scheme does not rebuild.
    pub(crate) fn of_metadata(
        fqn: &str,
        metadata: &TableMetadata,
    ) -> Result<Self, BifrostCatalogError> {
        let mismatch = |error: wyrd_spec::vala::BifrostError| {
            BifrostCatalogError::MetadataMismatch(error.to_string())
        };
        let table_version =
            crate::catalog::layout::table_version(fqn, metadata).map_err(mismatch)?;
        let spec_id = metadata.default_partition_spec_id();
        let sort_order_id = i32::try_from(metadata.default_sort_order_id()).map_err(|_| {
            BifrostCatalogError::MetadataMismatch(format!(
                "{fqn} default sort-order id exceeds the i32 domain"
            ))
        })?;
        let (layout, schema) =
            PhysicalLayout::of_iceberg(fqn, metadata, spec_id).map_err(mismatch)?;
        let partition_scheme = crate::catalog::PartitionScheme::of_wire(&layout.to_wire(), spec_id)
            .map_err(|error| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "{fqn} partition layout is invalid: {error}"
                ))
            })?
            .with_table_version(table_version);
        Ok(Self {
            table_version,
            spec_id,
            sort_order_id,
            schema,
            layout,
            partition_scheme,
        })
    }
}

/// Estimated-weight eviction limit of the node-wide decoded manifest cache.
///
/// Manifest and manifest-list paths embed a commit UUID, so entries are
/// immutable and never need invalidation; eviction is size-only LRU over
/// iceberg's estimated entry weight. This is not a hard memory ceiling: a
/// query still holding an evicted `Arc`, or loads in flight, can briefly
/// exceed it. It sits outside the Oracle memory root because decoded
/// manifests are small and shared across every query.
const MANIFEST_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Entry limit of the node-wide parsed metadata cache.
///
/// Only each table's current document is read by new queries, so the limit
/// bounds tables a node serves concurrently, with older versions evicted by
/// LRU. ponytail: counted in entries, not bytes; weigh by document size if
/// tables with long snapshot histories make entries large.
const METADATA_CACHE_ENTRIES: u64 = 1024;

/// Catalog pins observed by production code paths during serialized tests.
///
/// Classification and execution each used to pin the catalog, costing every
/// query two round trips for one file list. This counter lets a test assert
/// that a locally led query pins exactly once per table.
#[cfg(any(test, feature = "test-support"))]
static TEST_SEALED_PIN_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Resets and returns the observed catalog-pin count for a serialized test.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_sealed_pin_count_for_test() -> usize {
    TEST_SEALED_PIN_COUNT.swap(0, std::sync::atomic::Ordering::SeqCst)
}

/// Returns catalog pins observed since the last reset in a serialized test.
#[must_use]
#[cfg(any(test, feature = "test-support"))]
pub fn sealed_pin_count_for_test() -> usize {
    TEST_SEALED_PIN_COUNT.load(std::sync::atomic::Ordering::SeqCst)
}

/// Cut-read statements observed in serialized tests.
///
/// A successful query reads its whole cut in one statement and a metadata
/// `NotFound` race in exactly two, so the count is the observable that proves
/// neither per-table nor unbounded reads.
#[cfg(any(test, feature = "test-support"))]
static TEST_CUT_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Metadata reads still to be failed as object-store `NotFound`.
#[cfg(any(test, feature = "test-support"))]
static TEST_METADATA_NOT_FOUND_FAULTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Resets and returns the observed cut-read count.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_cut_reads_for_test() -> usize {
    TEST_CUT_READS.swap(0, std::sync::atomic::Ordering::SeqCst)
}

/// Makes the next `count` cut metadata reads fail the way a removed
/// document does: by reading a location that does not exist.
///
/// Stands in for a catalog move whose superseded document was deleted between
/// cut read and the metadata read, which a test cannot place at that exact
/// point from outside the query.
#[cfg(any(test, feature = "test-support"))]
pub fn inject_metadata_not_found_for_test(count: usize) {
    TEST_METADATA_NOT_FOUND_FAULTS.store(count, std::sync::atomic::Ordering::SeqCst);
}

/// How many times [`BifrostCatalog::alter_table`] plans and swaps an edit
/// whose pointer concurrent data commits keep moving.
const PUBLICATION_ATTEMPTS: usize = 4;

/// The pause armed by [`pause_next_alter_after_publication_for_test`]: the
/// alteration signals the first notify once its native publication is staged
/// in its tenant transaction, then waits on the second.
#[cfg(any(test, feature = "test-support"))]
static TEST_ALTER_PAUSE: std::sync::Mutex<
    Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
> = std::sync::Mutex::new(None);

/// Pauses the next [`BifrostCatalog::alter_table`] right after its native
/// publication is staged in its tenant transaction, before the control row,
/// notification, response, and commit.
///
/// The alteration notifies `published` and then waits for `release`, so a
/// test can place a competing edit, or drop the edit, at exactly that point.
///
/// # Panics
/// Panics only if a thread panicked while holding the pause lock.
#[cfg(any(test, feature = "test-support"))]
pub fn pause_next_alter_after_publication_for_test(
    published: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
) {
    *TEST_ALTER_PAUSE
        .lock()
        .expect("the alteration pause lock is never poisoned") = Some((published, release));
}

/// Takes and honors the pause armed for this alteration, if any.
///
/// # Panics
/// Panics only if a thread panicked while holding the pause lock.
#[cfg(any(test, feature = "test-support"))]
async fn pause_after_alter_publication_for_test() {
    let armed = TEST_ALTER_PAUSE
        .lock()
        .expect("the alteration pause lock is never poisoned")
        .take();
    if let Some((published, release)) = armed {
        published.notify_one();
        release.notified().await;
    }
}

impl BifrostCatalog {
    /// Reads one query's complete cut in one read-only tenant statement.
    ///
    /// Runs [`OracleTableCuts::read`] as one autocommit statement on a pooled
    /// connection: the statement binds the tenant itself, so the cut costs one
    /// round trip with no transaction. Nothing is recorded: the returned pointers stay readable for the
    /// query's deadline because Forge retains a replaced snapshot for at least
    /// the maximum query deadline.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::InvalidBinding`] when a table cannot be
    /// bound to `tenant`, [`BifrostCatalogError::TableNotFound`] when any table
    /// has no registration or catalog pointer visible to the tenant, and a SQL
    /// error when the connection or statement fails.
    pub async fn read_cut(
        &self,
        tenant: DataTenantId,
        tables: &[TableRef],
    ) -> Result<Vec<TableCut>, BifrostCatalogError> {
        #[cfg(any(test, feature = "test-support"))]
        TEST_CUT_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let bindings = tables
            .iter()
            .map(|table| {
                TenantTableBinding::resolve((tenant, table.clone()))
                    .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let refs = bindings
            .iter()
            .map(|binding| CutTableRef {
                namespace_name: &binding.logical_namespace,
                table_name: &binding.table_name,
            })
            .collect::<Vec<_>>();
        let mut conn = self.postgres.conn().await?;
        let cut = match OracleTableCuts::new(&mut conn, tenant).read(&refs).await {
            Err(vala_sql::SqlError::NoRows) => {
                let names = tables.iter().map(TableRef::fqn).collect::<Vec<_>>();
                return Err(BifrostCatalogError::TableNotFound(names.join(", ")));
            }
            other => other?,
        };
        Ok(cut)
    }

    /// Returns one query's cut from the node's cut cache, or reads it with
    /// [`Self::read_cut`] and caches it.
    ///
    /// Only cuts read at or after `not_before` are served (any when `None`);
    /// Oracle passes its deadline minus the maximum query deadline, so every
    /// served pointer outlives the query (see the `cut_cache` module). The cache serves
    /// nothing until [`Self::watch_cuts`] is listening, so without it every
    /// call reads Postgres.
    ///
    /// # Errors
    /// Returns the errors of [`Self::read_cut`]; a cache hit cannot fail.
    pub async fn read_cut_cached(
        &self,
        tenant: DataTenantId,
        tables: &[TableRef],
        not_before: Option<std::time::Instant>,
    ) -> Result<Vec<TableCut>, BifrostCatalogError> {
        let bindings = tables
            .iter()
            .map(|table| {
                TenantTableBinding::resolve((tenant, table.clone()))
                    .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.read_cut_cached_for_bindings(tenant, tables, &bindings, not_before)
            .await
            .map(|cuts| cuts.into_iter().map(Arc::unwrap_or_clone).collect())
    }

    /// Like [`Self::read_cut_cached`], reusing already-resolved
    /// [`TenantTableBinding`]s and returning shared `Arc<TableCut>` handles so
    /// cache hits avoid deep-cloning `TableCut`.
    ///
    /// # Errors
    /// Returns the errors of [`Self::read_cut`]; a cache hit cannot fail.
    pub(crate) async fn read_cut_cached_for_bindings(
        &self,
        tenant: DataTenantId,
        tables: &[TableRef],
        bindings: &[TenantTableBinding],
        not_before: Option<std::time::Instant>,
    ) -> Result<Vec<Arc<TableCut>>, BifrostCatalogError> {
        let refs = bindings
            .iter()
            .map(|binding| CutTableRef {
                namespace_name: &binding.logical_namespace,
                table_name: &binding.table_name,
            })
            .collect::<Vec<_>>();
        if let Some(cut) = self.cut_cache.get(tenant, &refs, not_before) {
            return Ok(cut);
        }
        let generation = self.cut_cache.fill_generation();
        let cut: Vec<Arc<TableCut>> = self
            .read_cut(tenant, tables)
            .await?
            .into_iter()
            .map(Arc::new)
            .collect();
        self.cut_cache
            .insert(generation, std::time::Instant::now(), &cut);
        Ok(cut)
    }

    /// Keeps the node's cut and definition caches coherent until `shutdown`:
    /// listens on one Vala pool connection for `bifrost_cut` notifications and
    /// drops each cut they name. The cut cache serves only while the
    /// subscription is live; see [`vala_sql::NotificationListener::watch`].
    ///
    /// A notification an edit sends also drops that table's cached
    /// registration and current definition, so this node's next admission
    /// binds the committed version. The definition cache, like the cut cache,
    /// serves only while subscribed, since a missed edit could otherwise
    /// leave a superseded definition current forever.
    pub async fn watch_cuts(&self, shutdown: tokio_util::sync::CancellationToken) {
        self.postgres
            .listener(CUT_CHANNEL)
            .watch(
                shutdown,
                |live| {
                    self.cut_cache.reset(live);
                    self.current.reset(live);
                },
                |payload| {
                    let Some(cut) = payload.strip_suffix(
                        vala_sql::queries::oracle_reader_authority::DEFINITION_CHANGE_SUFFIX,
                    ) else {
                        self.cut_cache.invalidate(payload);
                        return;
                    };
                    self.cut_cache.invalidate(cut);
                    let mut parts = cut.splitn(3, '|');
                    if let (Some(tenant), Some(namespace), Some(name)) =
                        (parts.next(), parts.next(), parts.next())
                        && let Some(tenant) = Uuid::parse_str(tenant)
                            .ok()
                            .and_then(|tenant| DataTenantId::new(tenant).ok())
                        && let Some(namespace) = BifrostNamespace::from_wire(namespace)
                    {
                        self.evict_current_definition(&TableRef::new(namespace, name), tenant);
                    }
                },
            )
            .await;
    }

    /// Drops `table`'s cached cut so the next read reaches Postgres.
    ///
    /// Oracle calls it when a captured Scribe reports a publication revision
    /// above the cut's: that cut predates rows the Scribe no longer serves
    /// live. A table that cannot be bound has no cached cut and is ignored.
    pub fn evict_cut(&self, tenant: DataTenantId, table: &TableRef) {
        if let Ok(binding) = TenantTableBinding::resolve((tenant, table.clone())) {
            self.cut_cache.evict(
                tenant,
                &CutTableRef {
                    namespace_name: &binding.logical_namespace,
                    table_name: &binding.table_name,
                },
            );
        }
    }

    /// Materializes one table of a read cut.
    ///
    /// Reads the exact metadata document the cut returned — from the
    /// node's metadata cache when this location was already parsed, never by
    /// rereading the pointer — pins its current snapshot's manifests,
    /// and reconciles the cut's unresolved hot candidates against that
    /// snapshot with the shared exact hot/Iceberg rule. The returned cut is
    /// then validated row by row against the tenant/table binding. Files that
    /// left the table's previously materialized cut have their cached
    /// dictionary fingerprints retired.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::InvalidBinding`] when the table cannot be
    /// bound, [`BifrostCatalogError::MetadataMismatch`] when the cut
    /// identity disagrees with the requested table or a manifest or hot row
    /// violates the binding, [`BifrostCatalogError::AmbiguousPublication`] when
    /// a candidate cannot be placed, and [`BifrostCatalogError::Iceberg`] when
    /// the metadata document or a manifest cannot be read; a missing document
    /// reports [`BifrostCatalogError::is_missing_object`].
    pub async fn materialize_cut(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
        acquired: TableCut,
    ) -> Result<PinnedSealedTable, BifrostCatalogError> {
        let binding = TenantTableBinding::resolve((tenant, table.clone()))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        self.materialize_cut_for_binding(binding, Arc::new(acquired))
            .await
    }

    /// Like [`Self::materialize_cut`], reusing an already-resolved
    /// [`TenantTableBinding`] and shared [`TableCut`] so the caller resolves
    /// each table once per attempt without deep-cloning cached cuts.
    ///
    /// # Errors
    /// Same conditions as [`Self::materialize_cut`].
    pub(crate) async fn materialize_cut_for_binding(
        &self,
        binding: TenantTableBinding,
        acquired: Arc<TableCut>,
    ) -> Result<PinnedSealedTable, BifrostCatalogError> {
        #[cfg(any(test, feature = "test-support"))]
        TEST_SEALED_PIN_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tenant = binding.tenant;
        if acquired.identity.tenant != tenant
            || acquired.identity.namespace_name != binding.logical_namespace
            || acquired.identity.table_name != binding.table_name
        {
            return Err(BifrostCatalogError::MetadataMismatch(
                "cut identity disagrees with the requested table".to_owned(),
            ));
        }
        let table_uid = TableUid::from_bytes(acquired.identity.table_uid);
        let publication_revisions = acquired.publication_revisions.clone();
        // A fault reads a document that does not exist, through the same
        // `FileIO`, so the reacquisition sees the production error shape.
        #[cfg(any(test, feature = "test-support"))]
        if TEST_METADATA_NOT_FOUND_FAULTS
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok()
        {
            let missing = format!("{}.removed", acquired.metadata_location);
            TableMetadata::read_from(&self.file_io, &missing).await?;
        }
        let metadata = if let Some(metadata) = self.metadata_cache.get(&acquired.metadata_location)
        {
            metadata
        } else {
            let metadata = Arc::new(
                TableMetadata::read_from(&self.file_io, &acquired.metadata_location).await?,
            );
            self.metadata_cache
                .insert(acquired.metadata_location.clone(), Arc::clone(&metadata));
            metadata
        };
        let snapshot_key: SnapshotCacheKey = (
            binding.tenant,
            table_uid,
            acquired.metadata_location.clone(),
            metadata.current_snapshot_id(),
        );
        let (iceberg_table, pinned) = if let Some(cached) = self.snapshot_cache.get(&snapshot_key) {
            let table = if let Some(table) = cached.iceberg_table.clone() {
                table
            } else {
                let identifier = binding.table_ident();
                self.cached_table(
                    &identifier,
                    metadata,
                    Some(acquired.metadata_location.clone()),
                )?
            };
            (table, cached)
        } else {
            let identifier = binding.table_ident();
            let iceberg_table = self.cached_table(
                &identifier,
                metadata,
                Some(acquired.metadata_location.clone()),
            )?;
            let built = self.pin_iceberg_snapshot(&iceberg_table, &binding).await?;
            let pinned = self.snapshot_cache.insert(snapshot_key, built);
            (iceberg_table, pinned)
        };
        let hot_candidates = if acquired.hot_files.is_empty() {
            Vec::new()
        } else {
            acquired.hot_files.clone()
        };
        let cut = HotFileCut::reconcile(
            hot_candidates,
            &pinned.file_paths,
            pinned.forge_publication_operation_id,
        );
        if cut.ambiguous_publication {
            return Err(BifrostCatalogError::AmbiguousPublication);
        }
        let hot_files = cut.hot_files;
        // Only a ledger-admitted snapshot records its live set, and the cut
        // cache reserves its own metadata charge before retaining it.
        if pinned.reservation.is_some()
            && let Some(files) = self.storage().immutable_file_cache()
        {
            self.cut_cache.retire_dropped_files(
                tenant,
                &CutTableRef {
                    namespace_name: &binding.logical_namespace,
                    table_name: &binding.table_name,
                },
                &pinned.file_paths,
                hot_files.iter().map(|row| row.file_path.as_str()),
                files,
                self.snapshot_cache.resources.as_ref(),
            );
        }
        let estimated_bytes = hot_cut_bytes(&binding, &hot_files, pinned.estimated_bytes)?;
        metrics::counter!(
            "bifrost_oracle_files_pruned_total",
            "source" => "hot_sealed",
            "reason" => "snapshot_overlap"
        )
        .increment(cut.represented as u64);
        let hot_manifest_digest = if hot_files.is_empty() {
            EMPTY_HOT_MANIFEST_DIGEST.to_owned()
        } else {
            digest_strings(hot_files.iter().map(|row| {
                format!(
                    "{}:{}:{}:{}",
                    row.file_path, row.file_size, row.wal_lsn_min, row.wal_lsn_max
                )
            }))
        };
        Ok(PinnedSealedTable {
            binding,
            table_uid,
            iceberg_table,
            snapshot_id: pinned.snapshot_id,
            snapshot_digest: pinned.snapshot_digest.clone(),
            iceberg_file_paths: Arc::clone(&pinned.file_paths),
            iceberg_files: Arc::clone(&pinned.files),
            cached_snapshot: pinned,
            hot_files,
            hot_manifest_digest,
            estimated_bytes,
            publication_revisions,
        })
    }

    /// Builds one immutable read table over this catalog's storage and the
    /// node-wide manifest cache.
    ///
    /// Uses the supplied metadata rather than reloading it, so building the
    /// table opens nothing. Cache keys are full manifest paths, so a hit can
    /// only be a manifest under this tenant's own table prefix.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Iceberg`] when the table cannot be built
    /// from the identity and metadata.
    fn cached_table(
        &self,
        identifier: &TableIdent,
        metadata: TableMetadataRef,
        metadata_location: Option<String>,
    ) -> Result<Table, BifrostCatalogError> {
        let manifest_cache = self.manifest_cache(identifier, &metadata)?;
        let mut builder = Table::builder()
            .file_io(self.file_io.clone())
            .metadata(metadata)
            .identifier(identifier.clone())
            .runtime(iceberg::Runtime::current())
            .disable_cache();
        if let Some(location) = metadata_location {
            builder = builder.metadata_location(location);
        }
        Ok(builder.build()?.with_object_cache(manifest_cache))
    }

    /// Returns the node-wide manifest cache, seeding it on first use.
    ///
    /// iceberg only constructs an `ObjectCache` as part of a table, so the
    /// first caller builds a throwaway table over the catalog's `FileIO` with
    /// [`MANIFEST_CACHE_BYTES`] and keeps its cache. Every consumer attaches
    /// the entries with `Table::with_object_cache`. A racing first caller builds a redundant seed and
    /// discards it.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Iceberg`] when the seed table cannot be
    /// built from the supplied identity and metadata.
    fn manifest_cache(
        &self,
        identifier: &TableIdent,
        metadata: &TableMetadataRef,
    ) -> Result<Arc<ObjectCache>, BifrostCatalogError> {
        if let Some(cache) = self.manifest_cache.get() {
            return Ok(Arc::clone(cache));
        }
        let seed = Table::builder()
            .file_io(self.file_io.clone())
            .metadata(Arc::clone(metadata))
            .identifier(identifier.clone())
            .runtime(iceberg::Runtime::current())
            .cache_size_bytes(MANIFEST_CACHE_BYTES)
            .build()?;
        Ok(Arc::clone(
            self.manifest_cache.get_or_init(|| seed.object_cache()),
        ))
    }

    /// Collects and validates the immutable files of one current Iceberg snapshot.
    ///
    /// # Errors
    ///
    /// Returns a catalog error when manifests cannot be read, a path escapes the
    /// tenant binding, file metadata conflicts, or byte accounting overflows.
    async fn pin_iceberg_snapshot(
        &self,
        iceberg_table: &Table,
        binding: &TenantTableBinding,
    ) -> Result<CachedPinnedSnapshot, BifrostCatalogError> {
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
        let Some(snapshot) = iceberg_table.metadata().current_snapshot() else {
            let snapshot_digest = digest_strings(snapshot_id.map(|id| id.to_string()));
            return Ok(CachedPinnedSnapshot {
                snapshot_id,
                forge_publication_operation_id: None,
                file_paths: Arc::new(file_paths),
                files: Arc::new(Vec::new()),
                estimated_bytes,
                snapshot_digest,
                data_files,
                sort_orders,
                file_sort_order_ids,
                has_key_metadata,
                has_deletes,
                iceberg_table: Some(iceberg_table.clone()),
                reservation: None,
            });
        };
        let forge_publication_operation_id = snapshot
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
            .transpose()?;
        // Read through the table's shared cache so any fallback `plan_files`
        // reuses these decoded manifests instead of decoding again.
        let cache = iceberg_table.object_cache();
        let manifests = cache
            .get_manifest_list(snapshot, &iceberg_table.metadata_ref())
            .await?;
        for manifest_file in manifests.entries() {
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
                let canonical = path
                    .strip_prefix(iceberg_table.metadata().location())
                    .and_then(|suffix| suffix.strip_prefix('/'))
                    .map_or_else(
                        || path.clone(),
                        |suffix| format!("{}/{suffix}", binding.object_prefix),
                    );
                if binding.validate_object_path(&canonical).is_none() {
                    return Err(BifrostCatalogError::MetadataMismatch(
                        "pinned snapshot contains a path outside the tenant/table binding"
                            .to_owned(),
                    ));
                }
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
        Ok(CachedPinnedSnapshot {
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
        })
    }

    /// Converts one already validated relative table object path into a storage URI.
    ///
    /// # Errors
    ///
    /// Returns a binding error when the path escapes the tenant-qualified table prefix.
    pub(crate) fn object_location(
        &self,
        binding: &TenantTableBinding,
        path: &str,
    ) -> Result<String, BifrostCatalogError> {
        let path = binding.validate_object_path(path).ok_or_else(|| {
            BifrostCatalogError::InvalidBinding(
                "object path escapes the tenant-qualified table prefix".to_owned(),
            )
        })?;
        Ok(format!("{}/{}", self.warehouse.trim_end_matches('/'), path))
    }
    /// Build the Redux Iceberg SQL catalog and tenant-scoped control-plane handle.
    ///
    /// The catalog does not resolve its own backend client. It is handed this
    /// node's one storage owner and binds Iceberg to it, so catalog metadata
    /// I/O, hot-footer reads, and publication all reach the same backend under
    /// the same governance rather than through three independently configured
    /// clients that merely happen to agree.
    ///
    /// # Errors
    /// Returns a catalog error when the Iceberg SQL catalog cannot be loaded.
    pub async fn new(
        catalog_uri: &str,
        storage: Arc<BifrostStorage>,
        postgres: ValaPostgres,
    ) -> Result<Self, BifrostCatalogError> {
        let backend = storage.backend();
        let warehouse = warehouse_uri(backend);
        let storage_properties = iceberg_catalog_properties(backend);
        let storage_factory = Arc::new(BifrostIcebergStorageFactory::new(
            Arc::clone(&storage),
            &warehouse,
        )) as Arc<dyn StorageFactory>;
        let file_io = FileIOBuilder::new(Arc::clone(&storage_factory))
            .with_props(storage_properties.clone())
            .build();
        let catalog = iceberg_sql::build_catalog(
            catalog_uri,
            &warehouse,
            storage_factory,
            storage_properties.clone(),
        )
        .await?;
        let snapshot_cache = SnapshotCache::new(
            SNAPSHOT_CACHE_MAX_BYTES,
            storage.metadata_resources().cloned(),
        );
        Ok(Self {
            catalog: Arc::new(catalog),
            postgres,
            file_io,
            objects: Arc::new(BifrostIcebergStorage::new(storage, &warehouse)),
            warehouse,
            manifest_cache: Arc::new(std::sync::OnceLock::new()),
            metadata_cache: mini_moka::sync::Cache::new(METADATA_CACHE_ENTRIES),
            snapshot_cache,
            current: Arc::default(),
            cut_cache: Arc::default(),
            default_target_file_size_bytes: crate::forge::compact::DEFAULT_TARGET_FILE_SIZE_BYTES,
        })
    }

    /// Sets the deployment Forge file target that table creation resolves an
    /// omitted target to; the compiled 1 GiB Forge default until set.
    ///
    /// The resolved value is stored in the new definition, so a later change
    /// to this deployment value never alters an existing table version.
    #[must_use]
    pub fn with_default_target_file_size_bytes(mut self, bytes: u64) -> Self {
        self.default_target_file_size_bytes = bytes;
        self
    }

    /// Retires the Oracle-owned catalog caches at Oracle shutdown, before the
    /// metadata ledger settles: the snapshot cache drops every entry and
    /// charges nothing afterwards, and the cut cache stops serving and drops
    /// its cuts and live file sets.
    pub(crate) fn retire_oracle_caches(&self) {
        self.snapshot_cache.retire();
        self.cut_cache.retire();
    }

    /// Borrows the node's one storage owner this catalog binds Iceberg to.
    #[must_use]
    pub fn storage(&self) -> &Arc<BifrostStorage> {
        self.objects.storage()
    }

    /// Borrows this warehouse's object store, the one `DataFusion`'s Parquet scan
    /// and Iceberg's footer loads read every Oracle object through.
    #[must_use]
    pub(crate) fn objects(&self) -> &Arc<BifrostIcebergStorage> {
        &self.objects
    }

    /// Borrow the exact Iceberg catalog used by Redux physical table registration.
    #[must_use]
    pub fn iceberg_catalog(&self) -> Arc<dyn iceberg::Catalog> {
        Arc::clone(&self.catalog) as Arc<dyn iceberg::Catalog>
    }

    /// Clones the exact storage adapter used by Redux Iceberg tables.
    #[must_use]
    pub fn file_io(&self) -> FileIO {
        self.file_io.clone()
    }

    /// Borrows the control-plane `PostgreSQL` pool owned by this catalog.
    #[must_use]
    pub(crate) fn postgres(&self) -> &ValaPostgres {
        &self.postgres
    }

    /// Writes `staged_table`'s Iceberg metadata document and atomically swaps
    /// the catalog pointer in a single tenant `PostgreSQL` transaction, fencing
    /// Atomically publishes `staged_table` in one `PostgreSQL` transaction
    /// serialized against table maintenance and fenced on optional
    /// `publication_deadline`, `pinned_table_version` (for
    /// `pinned_table_uuid`), and `expected_location`.
    ///
    /// Returns [`PublishSnapshotOutcome::Published`] when the SQL CAS
    /// committed, [`PublishSnapshotOutcome::Expired`] when fresh post-lock
    /// `PostgreSQL` time exceeded `publication_deadline`, or
    /// [`PublishSnapshotOutcome::Conflict`] when either the table's definition
    /// version or metadata location moved concurrently.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Iceberg`] when deriving or writing the
    /// staged metadata document fails, or [`BifrostCatalogError::Sql`] when
    /// acquiring, executing, or committing the tenant `PostgreSQL` transaction
    /// fails.
    pub(crate) async fn publish_pinned_snapshot(
        &self,
        tenant: DataTenantId,
        binding: &TenantTableBinding,
        pinned: (Uuid, TableVersion, Option<chrono::DateTime<chrono::Utc>>),
        expected_location: &str,
        staged_table: &Table,
    ) -> Result<vala_sql::queries::olap_catalog::PublishSnapshotOutcome, BifrostCatalogError> {
        use vala_sql::queries::olap_catalog::{PublishSnapshotOutcome, PublishSnapshotParams};

        let (pinned_table_uuid, pinned_table_version, publication_deadline) = pinned;
        let staged_location_str = staged_table.metadata_location_result()?;
        let staged_location: iceberg::MetadataLocation = staged_location_str.parse()?;
        staged_table
            .metadata()
            .write_to(staged_table.file_io(), &staged_location)
            .await?;
        let published_location = staged_location.to_string();

        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let table_uuid_str = pinned_table_uuid.to_string();
        let outcome = vala_sql::queries::olap_catalog::publish_snapshot(
            &mut conn,
            PublishSnapshotParams {
                namespace_name: &binding.logical_namespace,
                table_name: &binding.table_name,
                table_uuid: &table_uuid_str,
                table_version: pinned_table_version.get(),
                expected_location,
                published_location: &published_location,
                publication_deadline,
            },
        )
        .await?;
        if outcome != PublishSnapshotOutcome::Published {
            return Ok(outcome);
        }
        vala_sql::queries::oracle_reader_authority::BifrostTableMaintenanceAuthority::new(
            &mut conn,
        )
        .announce_cut_change(CutTableRef {
            namespace_name: &binding.logical_namespace,
            table_name: &binding.table_name,
        })
        .await?;
        conn.commit().await?;
        Ok(PublishSnapshotOutcome::Published)
    }

    /// Returns the deployment's default target data-file size in bytes.
    #[must_use]
    pub(crate) const fn default_target_file_size_bytes(&self) -> u64 {
        self.default_target_file_size_bytes
    }

    /// Register one logical table as a tenant-qualified physical Iceberg table.
    ///
    /// The logical FQN remains identical across organizations. The authenticated
    /// tenant is encoded only in the physical namespace and object prefix.
    ///
    /// # Errors
    /// Returns a typed catalog error for invalid fields/bindings, metadata drift,
    /// Iceberg failures, or SQL failures.
    pub async fn create_table(
        &self,
        request: CreateTableRequest,
    ) -> Result<TableUid, BifrostCatalogError> {
        if builtin_table(
            request
                .table
                .namespace
                .as_str()
                .strip_prefix("bifrost.")
                .unwrap_or_default(),
            &request.table.name,
        )
        .is_some()
        {
            return Err(BifrostCatalogError::MetadataMismatch(
                "built-in tables must be provisioned with ensure_builtin".to_owned(),
            ));
        }
        self.create_table_locked(request, None, CompactionRegistration::default())
            .await
            .map(|registration| registration.table_uid)
    }

    /// Register a caller-owned dataset in the tenant-qualified dataset namespace.
    ///
    /// Each option `compaction` declares becomes the new table's explicit
    /// Iceberg property — the file target as `write.target-file-size-bytes`,
    /// the type as `wyrd.forge.compaction.type`; an omitted option stores
    /// nothing and the table follows Forge's default. On an existing table each
    /// declared option must match the stored explicit value or be omitted.
    ///
    /// The answer is decided under the registration lock: `Created` for a new
    /// table, `AlreadyExists` for a repeat whose Iceberg schema, layout, and
    /// compaction match, and the table's uid and stored fingerprint either way.
    ///
    /// # Errors
    /// Returns a typed catalog error when the dataset name, schema, physical table,
    /// compaction target or type, or control row is invalid. A column with no
    /// Iceberg type is an Iceberg error: the caller refuses it first with
    /// `wyrd_types::schema::check_supported`.
    pub async fn register_dataset(
        &self,
        tenant: DataTenantId,
        attribution: Attribution,
        table: TableRef,
        user_fields: Vec<Field>,
        physical_layout: Option<PhysicalLayoutWire>,
        compaction: CompactionRegistration,
    ) -> Result<RegisterTableResponse, BifrostCatalogError> {
        if table.namespace != BifrostNamespace::Datasets {
            return Err(BifrostCatalogError::MetadataMismatch(
                "caller-owned registrations must use bifrost.datasets".to_owned(),
            ));
        }
        let registration = self
            .create_table_locked(
                CreateTableRequest {
                    table,
                    user_fields,
                    tenant,
                    attribution,
                    physical_layout,
                },
                None,
                compaction,
            )
            .await?;
        Ok(RegisterTableResponse {
            outcome: registration.outcome,
            table_uid: hex::encode(registration.table_uid.as_bytes()),
            fingerprint: hex::encode(registration.fingerprint.0),
            table_version: registration.table_version,
        })
    }

    /// Explicitly edit one table's definition and describe the committed
    /// result.
    ///
    /// Serves dynamic and built-in tables alike: a built-in's schema stays
    /// canonical, while its partition, sort, and Bloom lists may change. Under
    /// the table's registration lock the edit is planned from the current
    /// Iceberg definition, the whole edited schema and layout are validated
    /// through the one layout validator, and the edited metadata, stamped with
    /// the next table version, is written beside the current one. One tenant
    /// transaction then swaps the table's Iceberg pointer to it and records the
    /// version's retained reference through
    /// [`vala_sql::queries::olap_catalog::publish_definition`], refreshes the
    /// control row's fingerprint and layout projection, sends the
    /// definition-change notification, and projects the response. The swap
    /// refuses unless the table is still at `expected_table_version` and its
    /// pointer has not moved since the edit was planned; an ingest or Forge
    /// commit that moved it changes no definition, so the edit is planned
    /// again from the moved pointer, up to four attempts. On commit every
    /// listening node drops its cached definition, and this node drops its
    /// own. The response is therefore this edit's own definition, never a
    /// later edit's.
    ///
    /// # Cancellation and partial progress
    /// The edit commits or rolls back as one: dropping the future or failing
    /// before the tenant transaction commits leaves the pointer, version, control
    /// row, and every node's cache unchanged and consumes no version; the
    /// written metadata file stays unreferenced. An uncertain COMMIT is resolved
    /// from the pointer, so a returned edit committed. A dropped response can
    /// still hide a committed edit, after which a retry at the old version
    /// conflicts; describe the table to observe which version committed.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant has no
    /// such table, [`BifrostCatalogError::Registration`] carrying
    /// `TableVersionConflict` for a stale version, `TableVersionExhausted` at
    /// the maximum version, `InvalidTableEdit`, `InvalidPhysicalLayout`,
    /// `ReservedColumn`, `UnsupportedType`, or `SchemaParse` for an edit
    /// outside the contract, and metadata, SQL, or Iceberg errors otherwise.
    pub async fn alter_table(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
        alteration: TableAlteration,
    ) -> Result<BifrostTableDescription, BifrostCatalogError> {
        use std::str::FromStr;

        use wyrd_spec::vala::BifrostError;

        let binding = TenantTableBinding::resolve((tenant, table.clone()))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        let fqn = binding.table_ref.fqn();
        let builtin = builtin_table(
            table
                .namespace
                .as_str()
                .strip_prefix("bifrost.")
                .unwrap_or_default(),
            &table.name,
        );
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        acquire_table_advisory_lock(&mut conn, tenant, &fqn).await?;
        let row = vala_sql::queries::olap_catalog::get_by_fqn(&mut conn, &fqn)
            .await?
            .ok_or_else(|| BifrostCatalogError::TableNotFound(fqn.clone()))?;
        let identifier = binding.table_ident();
        let conflict = |table_version| {
            BifrostCatalogError::Registration(BifrostError::TableVersionConflict {
                table: fqn.clone(),
                table_version,
            })
        };
        // Ingest and Forge commits move the pointer without changing the
        // definition, so an edit whose swap misses is planned again from the
        // moved pointer; a changed version is refused at the top of the loop.
        // ponytail: a fixed attempt bound without backoff, as Iceberg's
        // default commit retry count; add backoff if hot tables exhaust it.
        let mut attempts = 0;
        let (metadata, location, fingerprint, layout_json, table_uid) = loop {
            let physical = self.catalog.load_table(&identifier).await?;
            let current = TableDefinition::of_metadata(&fqn, physical.metadata())?;
            if current.table_version != alteration.expected_table_version {
                return Err(conflict(current.table_version));
            }
            let edited = crate::catalog::alteration::edited_definition(
                &fqn,
                &current,
                physical.metadata(),
                builtin.is_some(),
                &alteration,
            )
            .map_err(BifrostCatalogError::Registration)?;
            let edited_arrow = edited
                .schema
                .as_ref()
                .map(iceberg::arrow::schema_to_arrow_schema)
                .transpose()?;
            let current_arrow;
            let arrow_schema = if let Some(schema) = &edited_arrow {
                schema
            } else {
                current_arrow = iceberg::arrow::schema_to_arrow_schema(&current.schema)?;
                &current_arrow
            };
            let (_, layout) =
                resolve_registration_layout(&fqn, &[], Some(&edited.layout), Some(arrow_schema))?;
            let mut updates = crate::catalog::alteration::definition_updates(
                &fqn,
                physical.metadata(),
                &current,
                edited.schema,
                &layout,
            )
            .map_err(BifrostCatalogError::Registration)?;
            if updates.is_empty() {
                return Err(BifrostCatalogError::Registration(
                    BifrostError::InvalidTableEdit {
                        table: fqn,
                        violation: wyrd_spec::vala::TableEditViolation::NoEffectiveChange,
                        column: None,
                    },
                ));
            }
            let next = current.table_version.next().ok_or_else(|| {
                BifrostCatalogError::Registration(BifrostError::TableVersionExhausted {
                    table: fqn.clone(),
                })
            })?;
            updates.push(iceberg::TableUpdate::SetProperties {
                updates: [(
                    crate::catalog::layout::TABLE_VERSION_PROPERTY.to_owned(),
                    next.to_string(),
                )]
                .into(),
            });
            let fingerprint = match (builtin, &edited_arrow) {
                (None, Some(schema)) => {
                    let user_fields = schema
                        .fields()
                        .iter()
                        .filter(|field| {
                            !crate::tables::managed_columns::is_managed_column(field.name())
                        })
                        .map(|field| crate::tables::iceberg_form(field))
                        .collect::<Result<Vec<_>, _>>()?;
                    SchemaFingerprint::from_arrow_schema(&Schema::new(user_fields)).0
                }
                _ => row.fingerprint.as_slice().try_into().map_err(|_| {
                    BifrostCatalogError::MetadataMismatch(format!(
                        "schema fingerprint length mismatch for {fqn}"
                    ))
                })?,
            };
            let layout_json = serde_json::to_value(layout.to_wire()).map_err(|error| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "canonical physical layout for {fqn} is not encodable: {error}"
                ))
            })?;
            let table_uid = TableUid::from_row(&row.table_uid, &fqn)?;
            // The new metadata is written beside the current one; it becomes the
            // table's definition only when the tenant transaction below commits.
            let base_location = physical.metadata_location_result()?;
            let mut builder = physical
                .metadata()
                .clone()
                .into_builder(Some(base_location.to_owned()));
            for update in updates {
                builder = update.apply(builder)?;
            }
            let metadata = builder.build()?.metadata;
            let location = iceberg::MetadataLocation::from_str(base_location)?
                .with_next_version()
                .try_with_new_metadata(&metadata)?;
            metadata.write_to(physical.file_io(), &location).await?;
            let location = location.to_string();
            if vala_sql::queries::olap_catalog::publish_definition(
                &mut conn,
                &binding.logical_namespace,
                &binding.table_name,
                &metadata.uuid().to_string(),
                next.get(),
                base_location,
                &location,
            )
            .await?
            {
                break (metadata, location, fingerprint, layout_json, table_uid);
            }
            attempts += 1;
            if attempts == PUBLICATION_ATTEMPTS {
                return Err(conflict(current.table_version));
            }
        };
        #[cfg(any(test, feature = "test-support"))]
        pause_after_alter_publication_for_test().await;

        // The conflict update keeps the row's stored creator attribution.
        vala_sql::queries::olap_catalog::upsert_table(
            &mut conn,
            table_uid.as_bytes(),
            &fqn,
            &fingerprint,
            &layout_json,
            Attribution::unresolved(),
        )
        .await?;
        vala_sql::queries::oracle_reader_authority::BifrostTableMaintenanceAuthority::new(
            &mut conn,
        )
        .announce_definition_change(CutTableRef {
            namespace_name: &binding.logical_namespace,
            table_name: &binding.table_name,
        })
        .await?;
        // The result is this edit's own committed metadata and control row,
        // projected while the registration lock still excludes a later edit.
        let projected = vala_sql::queries::olap_catalog::get_by_fqn(&mut conn, &fqn)
            .await?
            .ok_or_else(|| BifrostCatalogError::TableNotFound(fqn.clone()))?;
        let description = describe_metadata(&fqn, builtin, &projected, &metadata)?;
        // An uncertain COMMIT committed exactly when the pointer names this
        // edit's metadata, which the same transaction published.
        if let Err(error) = conn.commit().await
            && self
                .catalog
                .load_metadata_location(&identifier)
                .await
                .ok()
                .flatten()
                != Some(location)
        {
            return Err(error.into());
        }
        self.evict_current_definition(table, tenant);
        Ok(description)
    }

    /// Ensure one canonical built-in exists for a tenant.
    ///
    /// This is the only path that creates a built-in, and tenant provisioning
    /// and server boot are its only production callers: the server ensures the whole
    /// canonical inventory when it provisions a tenant and again for every
    /// active tenant at startup. Ingest and describe never create one and
    /// treat a missing built-in as an unregistered table.
    /// Repeating it for an existing built-in returns the same [`TableUid`].
    /// `attribution` is the verified creator pair: the platform operator that
    /// provisions the tenant, or [`Attribution::unresolved`] when no caller
    /// exists, as at startup reconciliation. Only the first registration
    /// records it; a repeat keeps the stored pair.
    ///
    /// While [`Self::watch_cuts`] is listening, a built-in this node has
    /// already resolved answers from the registration cache; only the first
    /// ensure per tenant and table takes the advisory lock and loads Iceberg
    /// metadata, then reads the control row once into the cache.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::MetadataMismatch`] when the definition
    /// names an unknown namespace, and otherwise the registration, fingerprint,
    /// metadata, Iceberg, or SQL error from the locked create path.
    pub async fn ensure_builtin(
        &self,
        tenant: DataTenantId,
        definition: &'static BuiltinTableDefinition,
        attribution: Attribution,
    ) -> Result<TableUid, BifrostCatalogError> {
        let namespace =
            BifrostNamespace::from_domain_namespace(definition.namespace).ok_or_else(|| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "unknown built-in namespace: {}",
                    definition.namespace
                ))
            })?;
        let table = TableRef::new(namespace, definition.name);
        if let Some(cached) = self.cached_registration(tenant, &table.fqn()) {
            return Ok(cached.table_uid);
        }
        self.create_table_locked(
            CreateTableRequest {
                table: table.clone(),
                user_fields: (definition.arrow_fields)(),
                tenant,
                attribution,
                physical_layout: Some((definition.physical_layout)()),
            },
            Some((definition.schema)()),
            CompactionRegistration::default(),
        )
        .await?;
        Ok(self.registration(&table, tenant).await?.table_uid)
    }

    /// Resolve one canonical layout and register the tenant-qualified table.
    ///
    /// The order is fixed and fail-closed: caller fields that name a managed
    /// column are rejected (a built-in's server-owned definition may declare
    /// one as content, as the code-axis `run_id` does), the
    /// binding and physical schema are resolved, the layout is canonicalized —
    /// all before a transaction opens. Inside the tenant transaction the
    /// advisory lock serializes concurrent registrations of the same FQN; an
    /// existing row is compared on schema fingerprint first, then on layout, so
    /// a schema conflict never masquerades as a layout conflict. An exact
    /// repeat of a prior registration is a no-op returning the same
    /// [`TableUid`] with [`RegisterOutcome::AlreadyExists`].
    ///
    /// A caller registration's fields are first replaced by their
    /// [`crate::tables::iceberg_form`], so its fingerprint, physical table, and
    /// every later description are the one Iceberg form; a spelling of the same
    /// Iceberg type therefore repeats rather than conflicts. A built-in is
    /// declared in that form already.
    ///
    /// `canonical_schema` is the built-in's own complete physical schema when
    /// this registration comes from [`Self::ensure_builtin`], and `None` for a
    /// caller registration, whose physical schema is derived from its user
    /// fields. It selects no resolver: every declaration, built-in or caller,
    /// resolves through the one [`PhysicalLayout::resolve`] entry point.
    ///
    /// `compaction` is checked for intrinsic shape before the transaction,
    /// compared under the advisory lock against an existing physical table's
    /// explicit target and type, and otherwise written as the new table's
    /// properties in its create transaction.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::ReservedColumn`] when a declaration
    /// names a server-owned column,
    /// [`BifrostCatalogError::Registration`] for an invalid or
    /// conflicting layout, compaction target, or compaction type,
    /// [`BifrostCatalogError::FingerprintMismatch`] for a schema conflict,
    /// [`BifrostCatalogError::Iceberg`] for a caller column with no Iceberg
    /// form, and metadata, SQL, or Iceberg errors otherwise.
    async fn create_table_locked(
        &self,
        request: CreateTableRequest,
        canonical_schema: Option<SchemaRef>,
        compaction: CompactionRegistration,
    ) -> Result<Registration, BifrostCatalogError> {
        let mut request = request;
        if canonical_schema.is_none() {
            reject_reserved_field_names(&request.user_fields)?;
            request.user_fields = request
                .user_fields
                .iter()
                .map(crate::tables::iceberg_form)
                .collect::<Result<_, _>>()?;
        }
        let binding = TenantTableBinding::resolve((request.tenant, request.table))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        let fqn = binding.table_ref.fqn();
        let fingerprint =
            SchemaFingerprint::from_arrow_schema(&Schema::new(request.user_fields.clone()));
        let (arrow_schema, layout) = resolve_registration_layout(
            &fqn,
            &request.user_fields,
            request.physical_layout.as_ref(),
            canonical_schema.as_deref(),
        )?;
        compaction.validate(&fqn)?;
        let layout_wire = layout.to_wire();
        let layout_json = serde_json::to_value(&layout_wire).map_err(|error| {
            BifrostCatalogError::MetadataMismatch(format!(
                "canonical physical layout for {fqn} is not encodable: {error}"
            ))
        })?;

        let mut conn = self.postgres.tenant_conn(request.tenant).await?;
        acquire_table_advisory_lock(&mut conn, request.tenant, &fqn).await?;
        let row = vala_sql::queries::olap_catalog::get_by_fqn(&mut conn, &fqn).await?;
        let table_ident = binding.table_ident();
        let physical_exists = self.catalog.table_exists(&table_ident).await?;

        if let Some(row) = row {
            if row.fingerprint.as_slice() != fingerprint.as_ref() {
                return Err(BifrostCatalogError::FingerprintMismatch(fqn));
            }
            if !physical_exists {
                return Err(BifrostCatalogError::MetadataMismatch(format!(
                    "control registration exists without physical table: {table_ident}"
                )));
            }
            let physical = self.catalog.load_table(&table_ident).await?;
            let table_version = self.validate_physical_table(
                &physical,
                &binding,
                &arrow_schema,
                (canonical_schema.is_none()).then_some(&layout),
            )?;
            compaction.assert_matches(physical.metadata(), &fqn)?;
            conn.commit().await?;
            return Ok(Registration {
                table_uid: TableUid::from_row(&row.table_uid, &row.fqn)?,
                outcome: RegisterOutcome::AlreadyExists,
                fingerprint,
                table_version,
            });
        }

        self.ensure_namespace(binding.physical_namespace()).await?;
        let table_version = if physical_exists {
            let physical = self.catalog.load_table(&table_ident).await?;
            let table_version = self.validate_physical_table(
                &physical,
                &binding,
                &arrow_schema,
                (canonical_schema.is_none()).then_some(&layout),
            )?;
            compaction.assert_matches(physical.metadata(), &fqn)?;
            table_version
        } else {
            self.create_physical_table(&binding, &arrow_schema, &layout, compaction)
                .await?;
            TableVersion::INITIAL
        };

        let table_uid = TableUid::new_v7();
        vala_sql::queries::olap_catalog::upsert_table(
            &mut conn,
            table_uid.as_bytes(),
            &fqn,
            &fingerprint.0,
            &layout_json,
            request.attribution,
        )
        .await?;
        conn.commit().await?;
        Ok(Registration {
            table_uid,
            outcome: RegisterOutcome::Created,
            fingerprint,
            table_version,
        })
    }

    /// Create the physical Iceberg table for one canonical layout.
    ///
    /// Called only when registration has established that no physical table
    /// exists yet. The table is always Iceberg format v3, so appends assign
    /// row lineage through the first-row-id mechanism and Forge rewrites carry
    /// it forward. Every physical decision — schema ids, partition spec, sort
    /// order, location, and the Bloom property — is derived from `layout` and
    /// `binding`, so the canonical layout stays the single authority for the
    /// table's shape. No data path is stored: Forge derives each rewrite's
    /// output location from the version it selects. The file target
    /// `compaction` declares, or else this catalog's deployment default, is
    /// written as `write.target-file-size-bytes`, so the definition fixes it;
    /// a declared compaction type is written as its property and an omitted
    /// one writes nothing.
    ///
    /// # Errors
    ///
    /// Returns a metadata mismatch when the layout cannot produce a partition
    /// spec or sort order, and an Iceberg error when schema conversion or the
    /// catalog create fails.
    async fn create_physical_table(
        &self,
        binding: &TenantTableBinding,
        arrow_schema: &Schema,
        layout: &PhysicalLayout,
        compaction: CompactionRegistration,
    ) -> Result<(), BifrostCatalogError> {
        let iceberg_schema = crate::tables::iceberg_schema_for(arrow_schema)?;
        let partition_spec = layout
            .iceberg_partition_spec(&iceberg_schema)
            .map_err(BifrostCatalogError::MetadataMismatch)?;
        let sort_order = layout
            .iceberg_sort_order(&iceberg_schema)
            .map_err(BifrostCatalogError::MetadataMismatch)?;
        let location = format!(
            "{}/{}",
            self.warehouse.trim_end_matches('/'),
            binding.object_prefix
        );
        let mut properties = std::collections::HashMap::from([(
            crate::catalog::layout::BLOOM_COLUMNS_PROPERTY.to_owned(),
            layout.bloom_columns_property(),
        )]);
        compaction.write_properties(&mut properties, self.default_target_file_size_bytes);
        let creation = TableCreation::builder()
            .name(binding.table_name.clone())
            .location(location)
            .schema(iceberg_schema)
            .format_version(FormatVersion::V3)
            .partition_spec(partition_spec)
            .sort_order(sort_order)
            .properties(properties)
            .build();
        self.catalog
            .create_table(binding.physical_namespace(), creation)
            .await?;
        Ok(())
    }

    /// Verify that a registered table is the physical table its registration
    /// declares, and return its current version.
    ///
    /// Registration and startup reconciliation call this before accepting
    /// existing physical state, preventing a control-plane row from silently
    /// pointing at a table with a different location or schema. The current
    /// definition must rebuild through the one layout validator. A caller
    /// registration passes its resolved `layout`, which must equal the
    /// committed one, so re-registration never alters a table. A built-in
    /// passes `None`: its schema stays canonical, but its layout is whatever
    /// the tenant last committed, and startup never reimposes the default.
    /// Bifrost tables exist only as Iceberg format v3, so any other format
    /// version is refused rather than migrated.
    ///
    /// # Errors
    ///
    /// Returns a metadata mismatch when the location, format version, schema,
    /// or current definition diverges, a layout mismatch when `layout`
    /// differs from the committed one, or an Iceberg error when its schema
    /// has no Arrow form. The schema must equal the expected one exactly, by
    /// name, order, nullability, and type at every depth, because registration
    /// only ever declares Iceberg's own Arrow form.
    fn validate_physical_table(
        &self,
        table: &Table,
        binding: &TenantTableBinding,
        expected_schema: &Schema,
        layout: Option<&PhysicalLayout>,
    ) -> Result<TableVersion, BifrostCatalogError> {
        let expected_location = format!(
            "{}/{}",
            self.warehouse.trim_end_matches('/'),
            binding.object_prefix
        );
        if table.metadata().location() != expected_location {
            return Err(BifrostCatalogError::MetadataMismatch(format!(
                "physical table location mismatch: expected {expected_location}, found {}",
                table.metadata().location()
            )));
        }
        if table.metadata().format_version() != FormatVersion::V3 {
            return Err(BifrostCatalogError::MetadataMismatch(format!(
                "physical table format version mismatch: expected v3, found {}",
                table.metadata().format_version()
            )));
        }
        let actual_schema =
            iceberg::arrow::schema_to_arrow_schema(table.metadata().current_schema())?;
        if !physical_schema_matches(expected_schema, &actual_schema) {
            return Err(BifrostCatalogError::MetadataMismatch(format!(
                "physical table schema mismatch: expected {expected_schema:?}, actual {actual_schema:?}"
            )));
        }
        let fqn = binding.table_ref.fqn();
        let definition = TableDefinition::of_metadata(&fqn, table.metadata())?;
        if layout.is_some_and(|layout| *layout != definition.layout) {
            return Err(BifrostCatalogError::Registration(
                wyrd_spec::vala::BifrostError::PhysicalLayoutMismatch { table: fqn },
            ));
        }
        Ok(definition.table_version)
    }

    /// Return the registered schema fingerprint and canonical physical layout
    /// for one tenant/logical table in a single control-row read.
    ///
    /// Scribe calls this once per admitted frame to resolve the table's
    /// partition granularity and Bloom recipe before planning, so no ingest
    /// path invents or defaults a layout of its own. It answers from the
    /// node's registration cache after the first read.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant does not
    /// own the registration, or a metadata error for a malformed fingerprint or
    /// an undecodable stored layout.
    ///
    /// # Panics
    /// Panics only if a thread panicked while holding the cache lock.
    pub async fn table_registration(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<(SchemaFingerprint, PhysicalLayoutWire), BifrostCatalogError> {
        let registration = self.registration(table, tenant).await?;
        Ok((registration.fingerprint, registration.layout))
    }

    /// Return the registered UID of one tenant/logical table.
    ///
    /// Answers from the node's registration cache when this table was found
    /// before, and otherwise from one control-row lookup whose result it then
    /// caches. Nothing is provisioned and no Iceberg metadata is loaded, so
    /// Gate can name a write destination's object scope on every frame and
    /// Oracle can resolve every query's tables without a Postgres round trip.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant does not
    /// own the registration, or a metadata or SQL error otherwise.
    ///
    /// # Panics
    /// Panics only if a thread panicked while holding the cache lock.
    pub async fn table_uid(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<TableUid, BifrostCatalogError> {
        Ok(self.registration(table, tenant).await?.table_uid)
    }

    /// Return the current definition new admission binds for one table.
    ///
    /// The registered table, not any declaration, assigns every physical field
    /// id, nested and managed fields included; Scribe stamps exactly the
    /// definition's ids into the objects it writes so Forge and Oracle resolve
    /// its columns by the table's own numbering. Answers from the node's cache
    /// when this table was loaded before and the node is still listening for
    /// edits, and otherwise loads the tenant-bound Iceberg table, caching its
    /// current definition only when no edit was heard during the load.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::InvalidBinding`] when the tenant-qualified
    /// binding cannot be resolved, the Iceberg error when the physical table
    /// cannot be loaded, and [`BifrostCatalogError::MetadataMismatch`] when
    /// the current metadata does not rebuild a valid definition.
    pub async fn current_definition(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<Arc<TableDefinition>, BifrostCatalogError> {
        let key = (tenant, table.fqn());
        if let Some(definition) = self
            .current
            .get(|entries| entries.definitions.get(&key).map(Arc::clone))
        {
            return Ok(definition);
        }
        let generation = self.current.fill_generation();
        let binding = TenantTableBinding::resolve((tenant, table.clone()))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        let loaded = self.catalog.load_table(&binding.table_ident()).await?;
        let definition = Arc::new(TableDefinition::of_metadata(&key.1, loaded.metadata())?);
        self.current.fill(generation, |entries| {
            entries.definitions.insert(key, Arc::clone(&definition));
        });
        Ok(definition)
    }

    /// Resolves the definition one retained version of a table declares.
    ///
    /// Seal, staged recovery, and publication call this with the version a
    /// batch was accepted under, so the batch is written exactly as accepted
    /// whatever the table's current version is. The current version answers
    /// from the cache; an older one reads its retained metadata reference and
    /// that immutable document. ponytail: an older version re-reads its
    /// reference per call; cache it if seals behind an edit become frequent.
    ///
    /// # Errors
    /// Returns the Iceberg error when the table or reference cannot be read and
    /// [`BifrostCatalogError::MetadataMismatch`] when the version is not
    /// retained for this table or its document does not declare it.
    pub async fn retained_definition(
        &self,
        binding: &TenantTableBinding,
        table_version: TableVersion,
    ) -> Result<Arc<TableDefinition>, BifrostCatalogError> {
        let fqn = binding.table_ref.fqn();
        let current = self
            .current_definition(&binding.table_ref, binding.tenant)
            .await?;
        if current.table_version == table_version {
            return Ok(current);
        }
        let identifier = binding.table_ident();
        let loaded = self.catalog.load_table(&identifier).await?;
        let location = self
            .catalog
            .load_table_version_location(
                &identifier,
                &loaded.metadata().uuid().to_string(),
                table_version.get(),
            )
            .await?
            .ok_or_else(|| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "{fqn} retains no table version {table_version}"
                ))
            })?;
        let metadata = if let Some(metadata) = self.metadata_cache.get(&location) {
            metadata
        } else {
            let metadata = Arc::new(TableMetadata::read_from(&self.file_io, &location).await?);
            self.metadata_cache
                .insert(location.clone(), Arc::clone(&metadata));
            metadata
        };
        let definition = TableDefinition::of_metadata(&fqn, &metadata)?;
        if definition.table_version != table_version {
            return Err(BifrostCatalogError::MetadataMismatch(format!(
                "{fqn} version {table_version} references a document at version {}",
                definition.table_version
            )));
        }
        Ok(Arc::new(definition))
    }

    /// Drops this node's cached registration and current definition of one
    /// table, so the next admission reads the version committed since; a load
    /// already in flight cannot refill either.
    pub fn evict_current_definition(&self, table: &TableRef, tenant: DataTenantId) {
        let key = (tenant, table.fqn());
        self.current.invalidate(|entries| {
            entries.definitions.remove(&key);
            entries.registrations.remove(&key);
        });
    }

    /// Return the registered user-schema fingerprint for one tenant/logical table.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant does not own
    /// the registration, or a metadata error for a malformed fingerprint.
    pub async fn table_schema_fingerprint(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<SchemaFingerprint, BifrostCatalogError> {
        let fqn = table.fqn();
        let row = self
            .lookup_table_row(&fqn, tenant)
            .await?
            .ok_or_else(|| BifrostCatalogError::TableNotFound(fqn.clone()))?;
        let fingerprint = row.fingerprint.as_slice().try_into().map_err(|_| {
            BifrostCatalogError::MetadataMismatch(format!(
                "schema fingerprint length mismatch for {fqn}"
            ))
        })?;
        Ok(SchemaFingerprint(fingerprint))
    }

    /// Return the physical Arrow schema a follower scan assignment must be
    /// built against for one tenant-qualified table.
    ///
    /// This is the provider's schema including managed columns, not the
    /// registered user schema. Both the assignment's projection closure and its
    /// fingerprint are derived from it, and the follower re-derives the same
    /// schema after resolution, so a caller that guesses either one is rejected.
    ///
    /// # Errors
    /// Returns a catalog error when the tenant does not own the registration or
    /// the physical provider cannot be built.
    pub async fn assignment_schema(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<SchemaRef, BifrostCatalogError> {
        // Schema only: the provider is built from the loaded metadata document
        // and dropped here, so this path opens no snapshot object.
        let fqn = table.fqn();
        let Some(_row) = self.lookup_table_row(&fqn, tenant).await? else {
            return Err(BifrostCatalogError::TableNotFound(fqn));
        };
        let binding = TenantTableBinding::resolve((tenant, table.clone()))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        let iceberg_table = self.catalog.load_table(&binding.table_ident()).await?;
        let provider = IcebergStaticTableProvider::try_new_from_table(iceberg_table)
            .await
            .map_err(provider_error)?;
        Ok(crate::oracle::exec::promote_utf8_to_view(
            &datafusion::datasource::TableProvider::schema(&provider),
        ))
    }

    /// List registrations visible under the exact tenant RLS bind.
    ///
    /// A registration whose namespace is no longer a [`BifrostNamespace`] —
    /// such as a stale development row for a retired table — names nothing
    /// Bifrost can serve, so it is left out like any unknown table.
    ///
    /// # Errors
    /// Returns a catalog error when SQL or row projection fails.
    pub async fn list_tables(
        &self,
        tenant: DataTenantId,
    ) -> Result<Vec<BifrostTableEntry>, BifrostCatalogError> {
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let rows = vala_sql::queries::olap_catalog::list_tables_for_tenant(&mut conn).await?;
        conn.commit().await?;
        rows.iter()
            .filter(|row| BifrostNamespace::split_fqn(&row.fqn).is_some())
            .map(entry_from_row)
            .collect()
    }

    /// Describe one tenant-qualified table and its stored physical schema.
    ///
    /// The version and physical layout are the current metadata's, so a
    /// definition edit is described with its own Bloom list and layout.
    ///
    /// # Errors
    /// Returns a catalog error for a missing registration, invalid binding,
    /// Iceberg load failure, or a stored schema or definition that does not
    /// rebuild.
    pub async fn describe_table(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<BifrostTableDescription, BifrostCatalogError> {
        let fqn = table.fqn();
        let builtin = builtin_table(
            table
                .namespace
                .as_str()
                .strip_prefix("bifrost.")
                .unwrap_or_default(),
            &table.name,
        );
        let row = self
            .lookup_table_row(&fqn, tenant)
            .await?
            .ok_or_else(|| BifrostCatalogError::TableNotFound(fqn.clone()))?;
        // A canonical built-in is described from its own declaration, not from
        // the Iceberg round trip: the stored schema renames nested list
        // elements, and it is the
        // ledger's shape that Scribe enforces on every canonical batch. The
        // registered field ids are the table's and Scribe stamps them itself,
        // so the description carries none.
        let binding = TenantTableBinding::resolve((tenant, table.clone()))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        let iceberg_table = self.catalog.load_table(&binding.table_ident()).await?;
        describe_metadata(&fqn, builtin, &row, iceberg_table.metadata())
    }

    /// Build an execution provider for one authenticated tenant's table.
    ///
    /// The control-plane lookup and physical Iceberg binding both use the
    /// authenticated tenant. Its data-file footers are tenant-proved by the
    /// Oracle scan that reads them, never by a row predicate.
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the control-plane row
    /// is absent for this tenant, [`BifrostCatalogError::InvalidBinding`] when
    /// the tenant-qualified physical binding cannot be resolved, a catalog error
    /// when the Iceberg table cannot be loaded, and
    /// [`BifrostCatalogError::DataFusion`] when the scan provider cannot be
    /// constructed.
    pub async fn provider(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<IcebergStaticTableProvider, BifrostCatalogError> {
        let fqn = table.fqn();
        let Some(_row) = self.lookup_table_row(&fqn, tenant).await? else {
            return Err(BifrostCatalogError::TableNotFound(fqn));
        };
        let binding = TenantTableBinding::resolve((tenant, table.clone()))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        let identifier = binding.table_ident();
        let loaded = self.catalog.load_table(&identifier).await?;
        let iceberg_table = self.cached_table(
            &identifier,
            loaded.metadata_ref(),
            loaded.metadata_location().map(ToOwned::to_owned),
        )?;
        IcebergStaticTableProvider::try_new_from_table(iceberg_table)
            .await
            .map_err(provider_error)
    }

    /// Resolves one registered tenant table pinned to an exact published
    /// snapshot.
    ///
    /// A follower must read the snapshot the leader planned and signed, not
    /// whichever one is current when the follower happens to resolve. Loading
    /// the table and then pinning is what turns a replaced snapshot into a
    /// resolution failure rather than a quiet read of newer files.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant has no
    /// such registered table, an invalid-binding error when the tenant-qualified
    /// identity cannot be derived, a catalog error when the table cannot be
    /// loaded, and [`BifrostCatalogError::DataFusion`] when the named snapshot
    /// is absent or the provider cannot be constructed over it.
    pub async fn pinned_provider(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
        snapshot_id: i64,
    ) -> Result<IcebergStaticTableProvider, BifrostCatalogError> {
        let fqn = table.fqn();
        let Some(_row) = self.lookup_table_row(&fqn, tenant).await? else {
            return Err(BifrostCatalogError::TableNotFound(fqn));
        };
        let binding = TenantTableBinding::resolve((tenant, table.clone()))
            .map_err(|error| BifrostCatalogError::InvalidBinding(error.to_string()))?;
        let identifier = binding.table_ident();
        let loaded = self.catalog.load_table(&identifier).await?;
        let iceberg_table = self.cached_table(
            &identifier,
            loaded.metadata_ref(),
            loaded.metadata_location().map(ToOwned::to_owned),
        )?;
        IcebergStaticTableProvider::try_new_from_table_snapshot(iceberg_table, snapshot_id)
            .await
            .map_err(provider_error)
    }

    async fn ensure_namespace(
        &self,
        namespace: &iceberg::NamespaceIdent,
    ) -> Result<(), BifrostCatalogError> {
        if !self.catalog.namespace_exists(namespace).await? {
            self.catalog
                .create_namespace(namespace, HashMap::new())
                .await?;
        }
        Ok(())
    }

    /// Returns one table's cached registration, reading its control row on a
    /// miss and caching it only when no edit was heard during the read.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant does not
    /// own the registration, a metadata error for a malformed UID,
    /// fingerprint, or stored layout, or the SQL error of the read.
    async fn registration(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<CachedRegistration, BifrostCatalogError> {
        let fqn = table.fqn();
        if let Some(cached) = self.cached_registration(tenant, &fqn) {
            return Ok(cached);
        }
        let generation = self.current.fill_generation();
        let row = self
            .lookup_table_row(&fqn, tenant)
            .await?
            .ok_or_else(|| BifrostCatalogError::TableNotFound(fqn.clone()))?;
        let fingerprint: [u8; 32] = row.fingerprint.as_slice().try_into().map_err(|_| {
            BifrostCatalogError::MetadataMismatch(format!(
                "schema fingerprint length mismatch for {fqn}"
            ))
        })?;
        let registration = CachedRegistration {
            table_uid: TableUid::from_row(&row.table_uid, &fqn)?,
            fingerprint: SchemaFingerprint(fingerprint),
            layout: layout_wire_from_row(&row)?,
        };
        self.current.fill(generation, |entries| {
            entries
                .registrations
                .insert((tenant, fqn), registration.clone());
        });
        Ok(registration)
    }

    /// Returns one table's registration when this node has already read it
    /// and is still listening for edits.
    fn cached_registration(&self, tenant: DataTenantId, fqn: &str) -> Option<CachedRegistration> {
        self.current.get(|entries| {
            entries
                .registrations
                .get(&(tenant, fqn.to_owned()))
                .cloned()
        })
    }

    async fn lookup_table_row(
        &self,
        fqn: &str,
        tenant: DataTenantId,
    ) -> Result<Option<vala_sql::row_types::olap_catalog::BifrostTableRow>, BifrostCatalogError>
    {
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let row = vala_sql::queries::olap_catalog::get_by_fqn(&mut conn, fqn).await?;
        conn.commit().await?;
        Ok(row)
    }
}

/// Projects one table's description from a control row and one metadata
/// document.
///
/// The version and the layout come from that one document, so a definition
/// edit is never described with another version's layout. A canonical
/// built-in's fields come from its own declaration (see
/// [`BifrostCatalog::describe_table`]); every other table's come from the
/// document's current schema.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when the row or the
/// document does not rebuild a description, and the Iceberg error when the
/// stored schema does not convert to Arrow.
fn describe_metadata(
    fqn: &str,
    builtin: Option<&BuiltinTableDefinition>,
    row: &vala_sql::row_types::olap_catalog::BifrostTableRow,
    metadata: &TableMetadata,
) -> Result<BifrostTableDescription, BifrostCatalogError> {
    let arrow_schema = if let Some(definition) = builtin {
        (definition.schema)()
    } else {
        Arc::new(iceberg::arrow::schema_to_arrow_schema(
            metadata.current_schema(),
        )?)
    };
    let described = described_fields_from_stored_schema(&arrow_schema)?;
    let definition = TableDefinition::of_metadata(fqn, metadata)?;
    Ok(BifrostTableDescription {
        entry: entry_from_row(row)?,
        table_version: definition.table_version,
        user_fields: described.user_fields,
        correlation_fields: described.correlation_fields,
        canonical_physical_fingerprint: builtin
            .and_then(|definition| (definition.canonical_physical_fingerprint)())
            .map(crate::tables::CanonicalPhysicalFingerprint::to_hex),
        physical_layout: definition.layout.to_wire(),
        compaction_target_file_size_bytes: explicit_compaction_target(metadata)?,
        compaction_type: explicit_compaction_type(metadata)?.map(CompactionTypeWire::from),
    })
}

/// Resolves the physical schema and canonical layout one registration writes.
///
/// The physical schema is `canonical_schema` when the caller supplied one — the
/// built-in's own complete schema — and `user_fields` plus the managed column
/// set otherwise.
///
/// There is one resolver. Built-in and caller declarations both run
/// [`PhysicalLayout::resolve`], so a built-in and a dynamic table declaring the
/// same layout over the same schema canonicalize byte-identically and the
/// engine can never refuse a declaration a caller could have made.
///
/// The resolved schema must map to at most [`MAX_PHYSICAL_LEAF_COLUMNS`]
/// Parquet leaf columns, managed columns included. Checking here, before any
/// table exists, is what lets every accepted write stage without a later
/// shape refusal.
///
/// # Errors
///
/// Returns [`BifrostCatalogError::Registration`] carrying `SchemaParse` when
/// the physical schema cannot be mapped to Parquet or exceeds the leaf limit,
/// and carrying a layout error when the declaration names a column absent from
/// the resolved schema or repeated within one list.
fn resolve_registration_layout(
    fqn: &str,
    user_fields: &[Field],
    declared: Option<&PhysicalLayoutWire>,
    canonical_schema: Option<&Schema>,
) -> Result<(Schema, PhysicalLayout), BifrostCatalogError> {
    let arrow_schema = canonical_schema.map_or_else(
        || {
            Schema::new(crate::tables::managed_columns::ensure_managed_columns(
                user_fields.to_vec(),
            ))
        },
        Clone::clone,
    );
    let schema_refusal = |detail: String| {
        BifrostCatalogError::Registration(wyrd_spec::vala::BifrostError::SchemaParse { detail })
    };
    let leaves = parquet::arrow::ArrowSchemaConverter::new()
        .convert(&arrow_schema)
        .map_err(|error| schema_refusal(format!("{fqn} has no Parquet mapping: {error}")))?
        .num_columns();
    if leaves > MAX_PHYSICAL_LEAF_COLUMNS {
        return Err(schema_refusal(format!(
            "{fqn} maps to {leaves} Parquet leaf columns including managed columns; \
             at most {MAX_PHYSICAL_LEAF_COLUMNS} are allowed"
        )));
    }
    let layout = PhysicalLayout::resolve(fqn, &arrow_schema, declared)
        .map_err(BifrostCatalogError::Registration)?;
    Ok((arrow_schema, layout))
}

async fn acquire_table_advisory_lock(
    conn: &mut wyrd_sql::TenantConn<'_>,
    tenant: DataTenantId,
    fqn: &str,
) -> Result<(), BifrostCatalogError> {
    let lock_key = format!("{}:{fqn}", tenant.as_uuid());
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(lock_key)
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
        .map_err(vala_sql::SqlError::from)
        .map_err(BifrostCatalogError::Sql)
}

/// Most Parquet leaf columns one registered table may map to, managed columns
/// included.
pub const MAX_PHYSICAL_LEAF_COLUMNS: usize = 256;

/// Iceberg property naming a table's explicit Forge compaction file target.
const TARGET_FILE_SIZE_PROPERTY: &str = TableProperties::PROPERTY_WRITE_TARGET_FILE_SIZE_BYTES;

/// Reads the compaction file target a physical table's definition stores.
///
/// Creation always stores one, declared or resolved from the deployment
/// default; `None` only for metadata that stores none.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when the stored property
/// is not a base-ten byte count.
fn explicit_compaction_target(
    metadata: &TableMetadata,
) -> Result<Option<u64>, BifrostCatalogError> {
    metadata
        .properties()
        .get(TARGET_FILE_SIZE_PROPERTY)
        .map(|raw| {
            raw.parse::<u64>().map_err(|error| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "stored {TARGET_FILE_SIZE_PROPERTY}={raw:?} is not a byte count: {error}"
                ))
            })
        })
        .transpose()
}

/// Reads the explicit compaction type a physical table stores.
///
/// `None` means the table declares none and Forge plans its `small-files` default.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when the stored property
/// is not a known compaction type spelling.
fn explicit_compaction_type(
    metadata: &TableMetadata,
) -> Result<Option<ForgeCompactionType>, BifrostCatalogError> {
    metadata
        .properties()
        .get(COMPACTION_TYPE_PROPERTY)
        .map(|raw| {
            ForgeCompactionType::parse(raw).map_err(|error| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "stored {COMPACTION_TYPE_PROPERTY}={raw:?} is invalid: {error}"
                ))
            })
        })
        .transpose()
}

/// The Forge compaction options one dataset registration declares.
///
/// Every option is optional and independent: a declared option becomes the
/// new table's Iceberg property in its create transaction, and on a
/// re-registration must equal the stored value. An omitted file target is
/// stored as the deployment default resolved at creation; an omitted type
/// stores nothing and plans `small-files`. Omission never conflicts on
/// re-registration. [`Default`] declares nothing, which is how built-ins
/// register.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactionRegistration {
    /// Soft file target Forge compacts toward, stored as
    /// `write.target-file-size-bytes`.
    pub target_file_size_bytes: Option<u64>,
    /// Physical compaction type a worker plans with, stored as
    /// `wyrd.forge.compaction.type`.
    pub compaction_type: Option<ForgeCompactionType>,
}

impl CompactionRegistration {
    /// Rejects a declaration Forge could never honor, before any durable write.
    ///
    /// Only the file target has intrinsic shape: it must be registrable under
    /// Forge's file-size policy. Every compaction type is valid on its own.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Registration`] carrying
    /// `InvalidCompactionTarget` when the declared target is not registrable.
    fn validate(&self, fqn: &str) -> Result<(), BifrostCatalogError> {
        match self.target_file_size_bytes {
            Some(bytes)
                if !crate::forge::managed::policy::registrable_target_file_size_bytes(bytes) =>
            {
                Err(BifrostCatalogError::Registration(
                    wyrd_spec::vala::BifrostError::InvalidCompactionTarget {
                        table: fqn.to_owned(),
                        bytes,
                    },
                ))
            }
            _ => Ok(()),
        }
    }

    /// Checks a re-registration's declared options against the stored table.
    ///
    /// Omission always matches and leaves the stored property untouched; a
    /// declared option must equal the table's explicit value, so declaring
    /// one for a table that stores none is a conflict. The target is checked
    /// before the type.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Registration`] carrying
    /// `CompactionTargetMismatch` or `CompactionTypeMismatch` for a differing
    /// declaration, and a metadata mismatch when a stored property is
    /// malformed.
    fn assert_matches(
        &self,
        metadata: &TableMetadata,
        fqn: &str,
    ) -> Result<(), BifrostCatalogError> {
        if let Some(bytes) = self.target_file_size_bytes
            && explicit_compaction_target(metadata)? != Some(bytes)
        {
            return Err(BifrostCatalogError::Registration(
                wyrd_spec::vala::BifrostError::CompactionTargetMismatch {
                    table: fqn.to_owned(),
                },
            ));
        }
        if let Some(kind) = self.compaction_type
            && explicit_compaction_type(metadata)? != Some(kind)
        {
            return Err(BifrostCatalogError::Registration(
                wyrd_spec::vala::BifrostError::CompactionTypeMismatch {
                    table: fqn.to_owned(),
                },
            ));
        }
        Ok(())
    }

    /// Adds the options to a new table's creation properties.
    ///
    /// An omitted file target resolves to `default_target_file_size_bytes`;
    /// an omitted compaction type writes nothing.
    fn write_properties(
        &self,
        properties: &mut HashMap<String, String>,
        default_target_file_size_bytes: u64,
    ) {
        properties.insert(
            TARGET_FILE_SIZE_PROPERTY.to_owned(),
            self.target_file_size_bytes
                .unwrap_or(default_target_file_size_bytes)
                .to_string(),
        );
        if let Some(kind) = self.compaction_type {
            properties.insert(
                COMPACTION_TYPE_PROPERTY.to_owned(),
                kind.as_str().to_owned(),
            );
        }
    }
}

/// Maps an Iceberg scan-provider construction failure into the catalog error
/// its callers document.
fn provider_error(error: IcebergError) -> BifrostCatalogError {
    BifrostCatalogError::DataFusion(datafusion::error::DataFusionError::External(Box::new(
        error,
    )))
}

/// Reports whether a physical Iceberg table's schema is the expected one.
///
/// The exact layout fingerprint — names, order, nullability, and Arrow types
/// at every depth — must match, and each column must be the same Iceberg type
/// through [`crate::tables::same_iceberg_type`], which tells a Variant from
/// its storage Struct at any depth where the metadata-free fingerprint
/// cannot. The fingerprint itself stays unchanged because sealed footers
/// persist it.
pub(crate) fn physical_schema_matches(expected: &Schema, actual: &Schema) -> bool {
    SchemaFingerprint::from_arrow_schema_exact(expected)
        == SchemaFingerprint::from_arrow_schema_exact(actual)
        && expected
            .fields()
            .iter()
            .zip(actual.fields())
            .all(|(expected, actual)| crate::tables::same_iceberg_type(expected, actual))
}

#[cfg(test)]
mod physical_schema_tests {
    //! The physical-table schema comparison registration reconciles against.

    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use wyrd_types::variant::{variant_field, variant_storage_type};

    use super::physical_schema_matches;

    /// A Variant and an ordinary Struct with its storage children are
    /// different physical schemas in both directions, at the top level and
    /// nested under a Struct or a List.
    ///
    /// # Panics
    ///
    /// Panics when any placement compares a Variant equal to its storage
    /// Struct, or a Variant stops matching itself.
    #[test]
    fn physical_schema_keeps_variant_identity_at_any_depth() {
        let variant = variant_field("payload", true);
        let storage = Field::new("payload", variant_storage_type(), true);
        let struct_child = |field: &Field| {
            Field::new(
                "outer",
                DataType::Struct(Fields::from(vec![field.clone()])),
                true,
            )
        };
        let list_element =
            |field: &Field| Field::new("outer", DataType::List(Arc::new(field.clone())), true);
        let placements = [
            ("top level", variant.clone(), storage.clone()),
            (
                "struct child",
                struct_child(&variant),
                struct_child(&storage),
            ),
            (
                "list element",
                list_element(&variant),
                list_element(&storage),
            ),
        ];
        for (placement, variant, storage) in placements {
            let variant = Schema::new(vec![variant]);
            let storage = Schema::new(vec![storage]);
            assert!(physical_schema_matches(&variant, &variant), "{placement}");
            assert!(!physical_schema_matches(&variant, &storage), "{placement}");
            assert!(!physical_schema_matches(&storage, &variant), "{placement}");
        }
    }

    /// The same columns in a different order are a different physical schema.
    ///
    /// Position is the whole comparison: nothing consults a declared Iceberg
    /// field id to call two orderings the same table.
    ///
    /// # Panics
    ///
    /// Panics when a reordered schema compares equal in either direction.
    #[test]
    fn physical_schema_rejects_reordered_columns() {
        let declared = Schema::new(vec![
            Field::new("attempt", DataType::Int64, false),
            Field::new("operation", DataType::Utf8, false),
        ]);
        let reordered = Schema::new(vec![
            Field::new("operation", DataType::Utf8, false),
            Field::new("attempt", DataType::Int64, false),
        ]);

        assert!(!physical_schema_matches(&declared, &reordered));
        assert!(!physical_schema_matches(&reordered, &declared));
    }
}

/// Validates every reconciled hot row against its binding and adds its bytes.
///
/// A hot row is only readable when it names this tenant and table, carries a
/// coherent size, row count, epoch, and WAL range, and resolves inside the
/// binding's object prefix. The returned estimate is `base` plus every row's
/// file size.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when a row violates its
/// binding or the byte estimate cannot be represented.
fn hot_cut_bytes(
    binding: &TenantTableBinding,
    hot_files: &[HotFileRow],
    base: u64,
) -> Result<u64, BifrostCatalogError> {
    hot_files.iter().try_fold(base, |total, row| {
        let valid_identity = row.data_tenant_id == binding.tenant.as_uuid()
            && row.namespace == binding.logical_namespace
            && row.table_name == binding.table_name
            && row.file_size > 0
            && row.row_count >= 0
            && row.writer_epoch >= 0
            && row.wal_lsn_min >= 0
            && row.wal_lsn_max >= row.wal_lsn_min
            && binding.validate_object_path(&row.file_path).is_some();
        if !valid_identity {
            return Err(BifrostCatalogError::MetadataMismatch(
                "sealed manifest row violates its tenant/table binding".to_owned(),
            ));
        }
        total
            .checked_add(u64::try_from(row.file_size).map_err(|_| {
                BifrostCatalogError::MetadataMismatch(
                    "hot manifest file size is invalid".to_owned(),
                )
            })?)
            .ok_or_else(|| {
                BifrostCatalogError::MetadataMismatch("sealed byte estimate overflow".to_owned())
            })
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use arrow::datatypes::{DataType, Field};

    use super::{
        CompactionRegistration, MAX_PHYSICAL_LEAF_COLUMNS, PinnedIcebergFile,
        resolve_registration_layout,
    };
    use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
    use crate::forge::{COMPACTION_TYPE_PROPERTY, ForgeCompactionType, ForgeTableSettings};
    use wyrd_spec::vala::api::CompactionTypeWire;

    /// Snapshot cache entries charge retained bytes on the shared Oracle
    /// ledger, continue uncached on admission refusal, and keep charges alive
    /// across eviction until the final borrower drops.
    #[test]
    fn snapshot_cache_charges_ledger_handles_refusal_and_retains_until_drop() {
        use mini_moka::sync::ConcurrentCacheExt as _;
        use std::collections::{BTreeSet, HashMap};
        use std::sync::Arc;

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let cap = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes;
        let idle = used();
        let cache =
            super::SnapshotCache::new(super::SNAPSHOT_CACHE_MAX_BYTES, Some(oracle.metadata()));

        let tenant = wyrd_spec::DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant");
        let table_uid = crate::catalog::TableUid::new_v7();
        let key = (
            tenant,
            table_uid,
            "s3://bucket/v1.metadata.json".to_owned(),
            Some(1),
        );
        let make_snapshot = || super::CachedPinnedSnapshot {
            snapshot_id: Some(1),
            forge_publication_operation_id: None,
            file_paths: Arc::new(BTreeSet::from(["t/a.parquet".to_owned()])),
            files: Arc::new(Vec::new()),
            estimated_bytes: 1024,
            snapshot_digest: "digest-1".to_owned(),
            data_files: vec![super::CachedSnapshotDataFile {
                data_file_path: "s3://bucket/t/a.parquet".to_owned(),
                file_size_in_bytes: 1024,
                record_count: 10,
                lower_bounds: HashMap::new(),
                upper_bounds: HashMap::new(),
                null_value_counts: HashMap::from([(1, 0)]),
                nan_value_counts: HashMap::new(),
            }],
            sort_orders: HashMap::new(),
            file_sort_order_ids: HashMap::new(),
            has_key_metadata: false,
            has_deletes: false,
            iceberg_table: None,
            reservation: None,
        };

        let held = cache.insert(key.clone(), make_snapshot());
        let after_insert = used();
        assert!(
            after_insert > idle,
            "nonempty snapshot entry must charge the shared ledger"
        );
        assert!(cache.get(&key).is_some(), "snapshot must be cached");

        cache.entries.invalidate(&key);
        cache.entries.sync();
        assert_eq!(
            used(),
            after_insert,
            "eviction must not release charge while borrower holds Arc"
        );
        drop(held);
        assert_eq!(used(), idle, "final owner drop releases snapshot charge");

        // Refusal returns valid snapshot uncached.
        let fill = oracle
            .metadata()
            .try_reserve_metadata(cap.saturating_sub(idle))
            .expect("exhaust ledger room");
        let uncached = cache.insert(key.clone(), make_snapshot());
        assert_eq!(uncached.snapshot_id, Some(1));
        assert!(
            cache.get(&key).is_none(),
            "refused snapshot must not enter cache"
        );
        drop(uncached);
        drop(fill);
        assert_eq!(used(), idle);
    }

    /// Retiring the snapshot cache at Oracle shutdown releases every cached
    /// entry's ledger charge, and an insert after retirement returns a valid
    /// snapshot that neither enters the cache nor holds a reservation.
    ///
    /// # Panics
    /// Panics when a ledger snapshot fails or a settlement assertion fails.
    #[test]
    fn snapshot_cache_retire_releases_charges_and_refuses_late_inserts() {
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache =
            super::SnapshotCache::new(super::SNAPSHOT_CACHE_MAX_BYTES, Some(oracle.metadata()));
        let tenant = wyrd_spec::DataTenantId::new_v7();
        let key = |version: &str| {
            (
                tenant,
                crate::catalog::TableUid::new_v7(),
                format!("s3://bucket/{version}.metadata.json"),
                Some(1),
            )
        };

        let cached = key("v1");
        drop(cache.insert(
            cached.clone(),
            super::CachedPinnedSnapshot::empty_for_test(),
        ));
        assert!(cache.get(&cached).is_some(), "admitted snapshot is cached");
        assert!(used() > idle, "the cached entry charges the ledger");

        cache.retire();
        assert!(cache.get(&cached).is_none(), "retire drops every entry");
        assert_eq!(used(), idle, "retire releases every cached charge");

        let late_key = key("v2");
        let late = cache.insert(
            late_key.clone(),
            super::CachedPinnedSnapshot::empty_for_test(),
        );
        assert_eq!(late.snapshot_id, Some(1), "late insert still serves");
        assert_eq!(late.charged_bytes(), 0, "late insert holds no reservation");
        assert!(cache.get(&late_key).is_none(), "late insert is not cached");
        assert_eq!(used(), idle, "late insert charges nothing");
    }

    /// A declared compaction type is written under Forge's own property in
    /// the hyphenated spelling Forge parses back to the same type, every wire
    /// value round-trips through the Forge type, and an empty declaration
    /// writes only the resolved file target, so Forge keeps its `small-files`
    /// default.
    ///
    /// # Panics
    /// Panics when a written property is missing, misspelled, or does not
    /// parse back into the declared type.
    #[test]
    fn compaction_registration_writes_the_forge_type_property() {
        for wire in [
            CompactionTypeWire::Auto,
            CompactionTypeWire::Full,
            CompactionTypeWire::SmallFiles,
            CompactionTypeWire::FilesWithDelete,
        ] {
            let kind = ForgeCompactionType::from(wire);
            assert_eq!(CompactionTypeWire::from(kind), wire);
            let mut properties = HashMap::new();
            CompactionRegistration {
                target_file_size_bytes: None,
                compaction_type: Some(kind),
            }
            .write_properties(&mut properties, 1);
            assert_eq!(properties.len(), 2);
            let settings =
                ForgeTableSettings::from_properties(&properties).expect("settings parse");
            assert_eq!(settings.compaction_type, kind);
        }
        let mut properties = HashMap::new();
        CompactionRegistration {
            target_file_size_bytes: None,
            compaction_type: Some(ForgeCompactionType::SmallFiles),
        }
        .write_properties(&mut properties, 1);
        assert_eq!(
            properties.get(COMPACTION_TYPE_PROPERTY).map(String::as_str),
            Some("small-files")
        );
        let mut omitted = HashMap::new();
        CompactionRegistration::default().write_properties(&mut omitted, 1);
        assert_eq!(
            omitted,
            HashMap::from([(super::TARGET_FILE_SIZE_PROPERTY.to_owned(), "1".to_owned())]),
            "an omitted target stores the supplied default and an omitted type nothing"
        );
        assert_eq!(
            ForgeTableSettings::from_properties(&omitted)
                .expect("defaults parse")
                .compaction_type,
            ForgeCompactionType::SmallFiles
        );
    }

    /// Builds one Forge-style rewrite output's manifest `DataFile` with typed
    /// time-column bounds under the given field id.
    ///
    /// Only the fields the pinned projection reads are populated; the rest keep
    /// their builder defaults so the fixture cannot accidentally supply
    /// evidence the projection is supposed to derive.
    fn rewrite_data_file(
        field_id: i32,
        lower: Option<iceberg::spec::Datum>,
        upper: Option<iceberg::spec::Datum>,
    ) -> iceberg::spec::DataFile {
        let mut lower_bounds = HashMap::new();
        let mut upper_bounds = HashMap::new();
        if let Some(lower) = lower {
            lower_bounds.insert(field_id, lower);
        }
        if let Some(upper) = upper {
            upper_bounds.insert(field_id, upper);
        }
        iceberg::spec::DataFileBuilder::default()
            .content(iceberg::spec::DataContentType::Data)
            .file_path("s3://warehouse/tenant/logs/records/rewrite-0.parquet".to_owned())
            .file_format(iceberg::spec::DataFileFormat::Parquet)
            .partition(iceberg::spec::Struct::empty())
            .record_count(4_096)
            .file_size_in_bytes(2_097_152)
            .lower_bounds(lower_bounds)
            .upper_bounds(upper_bounds)
            .partition_spec_id(0)
            .build()
            .expect("fixture rewrite data file builds")
    }

    /// A Forge rewrite output is discovered only through the committed Iceberg
    /// manifest: it is never inserted into `vala.file_list`, so its size, row
    /// count, and event-time interval must all come from the `DataFile` alone.
    ///
    /// The negative half is equally load-bearing: every defect class normalizes
    /// to retained-with-a-reason rather than to an exclusion or an error, so a
    /// rewrite output with unusable statistics is still scanned.
    #[test]
    fn forge_rewrite_manifest_bounds_survive_without_file_list_row() {
        let field_id = 42;
        let lower_micros = 1_787_493_600_000_000_i64;
        let upper_micros = 1_787_497_200_000_000_i64;
        let timestamptz = iceberg::spec::Datum::timestamptz_micros;

        let pinned = PinnedIcebergFile::from_manifest_entry(
            "tenant/logs/records/rewrite-0.parquet".to_owned(),
            &rewrite_data_file(
                field_id,
                Some(timestamptz(lower_micros)),
                Some(timestamptz(upper_micros)),
            ),
            Some(field_id),
        );
        assert_eq!(pinned.file_path, "tenant/logs/records/rewrite-0.parquet");
        assert_eq!(pinned.file_size, 2_097_152);
        assert_eq!(pinned.row_count, 4_096);
        assert_eq!(
            pinned.event_time,
            EventTimeStatistics::Bounded {
                min_micros: lower_micros,
                max_micros: upper_micros,
            }
        );

        // An absent upper bound is missing, not invalid: the writer recorded
        // nothing to decode.
        let half = PinnedIcebergFile::from_manifest_entry(
            "tenant/logs/records/rewrite-0.parquet".to_owned(),
            &rewrite_data_file(field_id, Some(timestamptz(lower_micros)), None),
            Some(field_id),
        );
        assert_eq!(
            half.event_time,
            EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing)
        );
        assert_eq!(half.row_count, 4_096);

        // A present bound of the wrong Iceberg type is invalid, and is still
        // retained rather than refused.
        let wrong_type = PinnedIcebergFile::from_manifest_entry(
            "tenant/logs/records/rewrite-0.parquet".to_owned(),
            &rewrite_data_file(
                field_id,
                Some(iceberg::spec::Datum::long(lower_micros)),
                Some(timestamptz(upper_micros)),
            ),
            Some(field_id),
        );
        assert_eq!(
            wrong_type.event_time,
            EventTimeStatistics::Unusable(EventTimeBoundsDefect::Invalid)
        );

        // A reversed interval is contradictory.
        let reversed = PinnedIcebergFile::from_manifest_entry(
            "tenant/logs/records/rewrite-0.parquet".to_owned(),
            &rewrite_data_file(
                field_id,
                Some(timestamptz(upper_micros)),
                Some(timestamptz(lower_micros)),
            ),
            Some(field_id),
        );
        assert_eq!(
            reversed.event_time,
            EventTimeStatistics::Unusable(EventTimeBoundsDefect::Contradictory)
        );

        // Bounds recorded under a different field id must not be read: a
        // manifest whose writer schema lacks the column fails open.
        let other_field = PinnedIcebergFile::from_manifest_entry(
            "tenant/logs/records/rewrite-0.parquet".to_owned(),
            &rewrite_data_file(
                field_id,
                Some(timestamptz(lower_micros)),
                Some(timestamptz(upper_micros)),
            ),
            Some(field_id + 1),
        );
        assert_eq!(
            other_field.event_time,
            EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing)
        );
    }

    /// Registration admits exactly 256 physical Parquet leaves, managed
    /// columns included, refuses the 257th with the typed schema refusal, and
    /// admits every built-in its eager creation resolves.
    ///
    /// # Panics
    /// Panics when the boundary schema is refused or the next one admitted.
    #[test]
    fn registration_admits_256_physical_leaves_including_managed_columns() {
        let managed = resolve_registration_layout("bifrost.datasets.probe", &[], None, None)
            .expect("an empty user schema resolves")
            .0;
        let managed_leaves = parquet::arrow::ArrowSchemaConverter::new()
            .convert(&managed)
            .expect("managed columns map to Parquet")
            .num_columns();
        let user = |count: usize| {
            (0..count)
                .map(|index| Field::new(format!("c{index}"), DataType::Int64, true))
                .collect::<Vec<_>>()
        };
        let at_limit = user(MAX_PHYSICAL_LEAF_COLUMNS - managed_leaves);
        resolve_registration_layout("bifrost.datasets.wide", &at_limit, None, None)
            .expect("256 physical leaves register");
        let over = user(MAX_PHYSICAL_LEAF_COLUMNS - managed_leaves + 1);
        let error = resolve_registration_layout("bifrost.datasets.wide", &over, None, None)
            .expect_err("257 physical leaves are refused");
        assert_eq!(
            error.into_public().code(),
            "WYRD_VALA_400_SCHEMA_PARSE",
            "the refusal is the typed schema error"
        );

        for definition in crate::tables::builtin_tables() {
            let fqn = format!("{}.{}", definition.namespace, definition.name);
            resolve_registration_layout(
                &fqn,
                &(definition.arrow_fields)(),
                Some(&(definition.physical_layout)()),
                Some(&(definition.schema)()),
            )
            .unwrap_or_else(|error| panic!("eagerly created built-in {fqn} registers: {error}"));
        }
    }
}

#[cfg(all(test, feature = "test-support"))]
mod production_pin_tests {
    use std::collections::HashMap;
    use std::path::Path;

    use iceberg::transaction::{ApplyTransactionAction, Transaction};
    use secrecy::ExposeSecret as _;
    use wyrd_spec::DataTenantId;

    use crate::storage::BifrostStorage;

    use std::sync::Arc;

    use super::{BifrostCatalog, CompactionRegistration, PinnedSealedTable};
    use crate::catalog::TableRef;
    use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
    use crate::namespaces::BifrostNamespace;

    /// One committed data file's canonical name and the bounds it carries.
    struct ManifestCase {
        /// Object file name committed under the tenant table's location.
        name: &'static str,
        /// Lower bound the writer recorded, if any.
        lower: Option<iceberg::spec::Datum>,
        /// Upper bound the writer recorded, if any.
        upper: Option<iceberg::spec::Datum>,
        /// Statistics the pinned cut must derive from that manifest evidence.
        expected: EventTimeStatistics,
    }

    /// Builds a storage owner over one local warehouse root.
    ///
    /// The catalog runs its Iceberg I/O through the node's storage owner, so a
    /// catalog fixture composes the same owner production does.
    ///
    /// # Panics
    /// Panics when the fixture storage policy or local root is invalid.
    pub(super) fn local_storage_owner(root: &Path) -> Arc<BifrostStorage> {
        BifrostStorage::for_test(root, false)
    }

    /// Builds the manifest evidence table one committed cut must reproduce.
    ///
    /// Extracted from its test so the scenario reads as commit-then-assert:
    /// the cases are fixture data, not part of the behavior under test.
    fn manifest_cases(lower_micros: i64, upper_micros: i64) -> [ManifestCase; 4] {
        let timestamptz = iceberg::spec::Datum::timestamptz_micros;
        [
            ManifestCase {
                name: "valid.parquet",
                lower: Some(timestamptz(lower_micros)),
                upper: Some(timestamptz(upper_micros)),
                expected: EventTimeStatistics::Bounded {
                    min_micros: lower_micros,
                    max_micros: upper_micros,
                },
            },
            ManifestCase {
                name: "missing.parquet",
                lower: Some(timestamptz(lower_micros)),
                upper: None,
                expected: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            },
            ManifestCase {
                // A manifest bound is serialized as raw bytes and re-typed
                // from the writer schema on read, so a wrong-typed datum
                // cannot survive a real round trip; the projection test
                // above covers that class. What production *can* observe is
                // a well-typed value that names no representable instant.
                name: "malformed.parquet",
                lower: Some(timestamptz(i64::MAX)),
                upper: Some(timestamptz(upper_micros)),
                expected: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Invalid),
            },
            ManifestCase {
                name: "contradictory.parquet",
                lower: Some(timestamptz(upper_micros)),
                upper: Some(timestamptz(lower_micros)),
                expected: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Contradictory),
            },
        ]
    }

    /// Builds one committed data file per manifest case under the live table.
    ///
    /// Bounds are keyed by the physical writer field id rather than by name,
    /// which is exactly the binding the pinned cut must resolve on read.
    ///
    /// # Panics
    /// Panics when the fixture instant does not bucket or a data file does not
    /// build, both of which mean the fixture itself is wrong.
    fn manifest_data_files(
        physical: &iceberg::table::Table,
        field_id: i32,
        cases: &[ManifestCase],
        lower_micros: i64,
    ) -> Vec<iceberg::spec::DataFile> {
        let partition = crate::catalog::layout::TimeGranularity::Hour
            .bucket(
                chrono::DateTime::from_timestamp_micros(lower_micros)
                    .expect("fixture instant is representable"),
            )
            .expect("fixture instant buckets");
        let location = physical.metadata().location().to_owned();
        let data_files = cases.iter().map(|case| {
            let mut lower_bounds = HashMap::new();
            let mut upper_bounds = HashMap::new();
            if let Some(lower) = case.lower.clone() {
                lower_bounds.insert(field_id, lower);
            }
            if let Some(upper) = case.upper.clone() {
                upper_bounds.insert(field_id, upper);
            }
            iceberg::spec::DataFileBuilder::default()
                .content(iceberg::spec::DataContentType::Data)
                .file_path(format!("{location}/data/{}", case.name))
                .file_format(iceberg::spec::DataFileFormat::Parquet)
                .partition(iceberg::spec::Struct::from_iter([Some(
                    partition.iceberg_partition_literal(),
                )]))
                .record_count(4_096)
                .file_size_in_bytes(2_097_152)
                .lower_bounds(lower_bounds)
                .upper_bounds(upper_bounds)
                .partition_spec_id(physical.metadata().default_partition_spec_id())
                .sort_order_id(
                    i32::try_from(physical.metadata().default_sort_order_id())
                        .expect("fixture sort order id fits i32"),
                )
                .build()
                .expect("fixture data file builds")
        });
        data_files.collect()
    }

    /// The registration cache keeps found UIDs and never remembers a miss.
    ///
    /// A table looked up before it exists must still be found on the first
    /// lookup after it registers, and every later lookup must return the UID
    /// registration minted.
    ///
    /// # Panics
    /// Panics when the fixture or registration fails, when the unregistered
    /// lookup succeeds, or when a later lookup misses or returns another UID.
    #[test]
    fn registration_cache_keeps_found_uids_only() {
        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture");
            let tenant = fixture.data_tenant_id();
            let table = TableRef::new(BifrostNamespace::Datasets, "registered_later");
            assert!(matches!(
                catalog.table_uid(&table, tenant).await,
                Err(crate::catalog::BifrostCatalogError::TableNotFound(_))
            ));
            let registered = catalog
                .register_dataset(
                    tenant,
                    wyrd_spec::auth::Attribution::unresolved(),
                    table.clone(),
                    vec![arrow::datatypes::Field::new(
                        "value",
                        arrow::datatypes::DataType::Int64,
                        true,
                    )],
                    None,
                    CompactionRegistration::default(),
                )
                .await
                .expect("dataset registers");
            for _ in 0..2 {
                assert_eq!(
                    hex::encode(
                        catalog
                            .table_uid(&table, tenant)
                            .await
                            .expect("the registered table resolves")
                            .as_bytes()
                    ),
                    registered.table_uid
                );
            }
        });
    }

    /// An edit dropped after its native publication is staged, before its
    /// tenant transaction commits, publishes nothing.
    ///
    /// The pointer, table version, and control row all keep version 1, and
    /// the same edit then commits exactly version 2, which a leaked pointer
    /// or version reference would refuse.
    ///
    /// # Panics
    /// Panics when the fixture, registration, or describe fails, the dropped
    /// edit finishes, anything of it is described, or the repeated edit does
    /// not commit version 2 with its Bloom list.
    #[test]
    fn a_dropped_edit_publishes_nothing() {
        use wyrd_spec::vala::ids::TableVersion;

        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture");
            let tenant = fixture.data_tenant_id();
            let table = TableRef::new(BifrostNamespace::Datasets, "dropped_edit");
            catalog
                .register_dataset(
                    tenant,
                    wyrd_spec::auth::Attribution::unresolved(),
                    table.clone(),
                    vec![arrow::datatypes::Field::new(
                        "value",
                        arrow::datatypes::DataType::Int64,
                        true,
                    )],
                    None,
                    CompactionRegistration::default(),
                )
                .await
                .expect("dataset registers");
            let edit = || crate::catalog::TableAlteration {
                expected_table_version: TableVersion::INITIAL,
                physical_layout: wyrd_spec::vala::api::PhysicalLayoutEdit {
                    bloom_columns: Some(vec!["value".to_owned()]),
                    ..Default::default()
                },
                add_columns: Vec::new(),
                rename_columns: Vec::new(),
            };

            let published = Arc::new(tokio::sync::Notify::new());
            super::pause_next_alter_after_publication_for_test(
                Arc::clone(&published),
                Arc::new(tokio::sync::Notify::new()),
            );
            tokio::select! {
                () = published.notified() => {}
                finished = catalog.alter_table(tenant, &table, edit()) => {
                    panic!("the paused edit finished: {finished:?}")
                }
            }

            let unchanged = catalog
                .describe_table(&table, tenant)
                .await
                .expect("describe the table");
            assert_eq!(unchanged.table_version, TableVersion::INITIAL);
            assert!(unchanged.physical_layout.bloom_columns.is_empty());
            let committed = catalog
                .alter_table(tenant, &table, edit())
                .await
                .expect("the same edit commits");
            assert_eq!(
                committed.table_version,
                TableVersion::INITIAL.next().expect("v2")
            );
            assert_eq!(committed.physical_layout.bloom_columns, ["value"]);
            assert_eq!(
                catalog
                    .describe_table(&table, tenant)
                    .await
                    .expect("describe the table"),
                committed
            );
        });
    }

    /// An omitted file target is resolved into the version-1 definition.
    ///
    /// Creation under deployment default A stores A, so Forge extracts A from
    /// that definition under both A and a later default B; only a table
    /// created under B stores B, and re-registering the first under B leaves
    /// its stored target unchanged.
    ///
    /// # Panics
    /// Panics when the fixture, a registration, or a load fails, or when a
    /// stored or extracted target differs from the default its table was
    /// created under.
    #[test]
    fn an_omitted_target_is_fixed_by_the_creating_deployment() {
        const A: u64 = 256 * 1024 * 1024;
        const B: u64 = 512 * 1024 * 1024;
        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let mut catalogs = Vec::new();
            for bytes in [A, B] {
                catalogs.push(
                    BifrostCatalog::new(
                        fixture.catalog_dsn().expose_secret(),
                        local_storage_owner(warehouse.path()),
                        fixture.vala_postgres().clone(),
                    )
                    .await
                    .expect("redux catalog builds over the fixture")
                    .with_default_target_file_size_bytes(bytes),
                );
            }
            let (under_a, under_b) = (&catalogs[0], &catalogs[1]);
            let tenant = fixture.data_tenant_id();
            let register = async |catalog: &BifrostCatalog, name: &'static str| {
                catalog
                    .register_dataset(
                        tenant,
                        wyrd_spec::auth::Attribution::unresolved(),
                        TableRef::new(BifrostNamespace::Datasets, name),
                        vec![arrow::datatypes::Field::new(
                            "value",
                            arrow::datatypes::DataType::Int64,
                            true,
                        )],
                        None,
                        CompactionRegistration::default(),
                    )
                    .await
            };
            let stored = |name: &'static str| {
                let binding = crate::catalog::TenantTableBinding::resolve((
                    tenant,
                    TableRef::new(BifrostNamespace::Datasets, name),
                ))
                .expect("binding resolves");
                let catalog = under_a.iceberg_catalog();
                async move {
                    catalog
                        .load_table(&binding.table_ident())
                        .await
                        .expect("physical table loads")
                        .metadata()
                        .clone()
                }
            };
            register(under_a, "target_a")
                .await
                .expect("registers under A");
            let created_a = stored("target_a").await;
            for deployment in [A, B] {
                let config = crate::forge::ForgeConfig {
                    default_target_file_size_bytes: deployment,
                    ..crate::forge::ForgeConfig::default()
                };
                assert_eq!(
                    crate::forge::managed::policy::ForgeTablePolicy::extract(&created_a, &config)
                        .expect("the stored target is admissible")
                        .target_file_size_bytes,
                    A,
                    "deployment {deployment} does not move the definition's target"
                );
            }

            let repeated = register(under_b, "target_a")
                .await
                .expect("re-registers under B");
            assert_eq!(
                repeated.outcome,
                wyrd_spec::vala::api::RegisterOutcome::AlreadyExists
            );
            register(under_b, "target_b")
                .await
                .expect("registers under B");
            for (name, expected) in [("target_a", A), ("target_b", B)] {
                assert_eq!(
                    super::explicit_compaction_target(&stored(name).await)
                        .expect("stored target parses"),
                    Some(expected),
                    "{name} stores the default it was created under"
                );
            }
        });
    }

    /// A built-in a listening node has ensured is ensured again without
    /// Postgres.
    ///
    /// Only the first ensure per tenant and table may take the advisory lock
    /// and load Iceberg metadata. The node is marked listening as
    /// [`BifrostCatalog::watch_cuts`] does once subscribed; closing the pool
    /// after the first ensure makes any later round trip fail.
    ///
    /// # Panics
    /// Panics when the fixture or the first ensure fails, or when the second
    /// ensure fails or returns another UID.
    #[test]
    fn ensured_builtin_answers_from_the_registration_cache() {
        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture");
            let tenant = fixture.data_tenant_id();
            let spans = crate::tables::builtin_table("traces", "spans").expect("spans is built in");
            catalog.current.reset(true);
            let first = catalog
                .ensure_builtin(tenant, spans, wyrd_spec::auth::Attribution::unresolved())
                .await
                .expect("the first ensure registers");
            fixture.vala_postgres().pool().close().await;

            let again = catalog
                .ensure_builtin(tenant, spans, wyrd_spec::auth::Attribution::unresolved())
                .await
                .expect("the second ensure answers from the cache");

            assert_eq!(again, first);
        });
    }

    /// Every canonical built-in is created through [`BifrostCatalog::ensure_builtin`].
    ///
    /// Tenant provisioning and server startup ensure the whole
    /// [`crate::tables::builtin_tables`] inventory, so each definition must
    /// register — which also proves no built-in declares a reserved column —
    /// and must then resolve to the UID its ensure returned.
    ///
    /// # Panics
    /// Panics when the fixture fails, when any built-in cannot be ensured, or
    /// when an ensured built-in does not resolve to its returned UID.
    #[test]
    fn every_builtin_is_created_through_ensure_builtin() {
        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture");
            let tenant = fixture.data_tenant_id();
            for definition in crate::tables::builtin_tables() {
                let fqn = format!("{}.{}", definition.namespace, definition.name);
                let created = catalog
                    .ensure_builtin(
                        tenant,
                        definition,
                        wyrd_spec::auth::Attribution::unresolved(),
                    )
                    .await
                    .unwrap_or_else(|error| panic!("built-in {fqn} is ensured: {error}"));
                let namespace = BifrostNamespace::from_domain_namespace(definition.namespace)
                    .expect("every built-in namespace is known");
                assert_eq!(
                    catalog
                        .table_uid(&TableRef::new(namespace, definition.name), tenant)
                        .await
                        .unwrap_or_else(|error| panic!("built-in {fqn} resolves: {error}")),
                    created,
                    "built-in {fqn} resolves to the UID its ensure returned"
                );
            }
        });
    }

    /// Deletes every Avro manifest and manifest-list object under `root`.
    ///
    /// Removing them after a pin leaves the node-wide manifest cache as the
    /// only source a later plan can decode from.
    ///
    /// # Panics
    /// Panics when the warehouse cannot be listed, an object cannot be
    /// removed, or no manifest object exists to remove.
    fn delete_manifest_objects(root: &std::path::Path) {
        let mut deleted = 0_usize;
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).expect("warehouse directory lists") {
                let path = entry.expect("warehouse entry reads").path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "avro") {
                    std::fs::remove_file(path).expect("manifest object deletes");
                    deleted += 1;
                }
            }
        }
        assert!(deleted > 0, "the append wrote manifests");
    }

    /// Reads and materializes one table's current cut the way Oracle does.
    ///
    /// # Panics
    /// Panics when the cut read or materialization fails.
    async fn pin_current(
        catalog: &BifrostCatalog,
        tenant: DataTenantId,
        table: &TableRef,
    ) -> PinnedSealedTable {
        let cut = catalog
            .read_cut(tenant, std::slice::from_ref(table))
            .await
            .expect("the registered table reads")
            .pop()
            .expect("one table cut");
        catalog
            .materialize_cut(tenant, table, cut)
            .await
            .expect("the committed snapshot pins")
    }

    /// Plans the current snapshot through a fresh cached table and returns how
    /// many file tasks it produced.
    ///
    /// # Panics
    /// Panics when the table cannot be reloaded, built, or planned.
    async fn planned_file_count(
        catalog: &BifrostCatalog,
        identifier: &iceberg::TableIdent,
    ) -> usize {
        use futures_util::TryStreamExt as _;
        let loaded = catalog
            .iceberg_catalog()
            .load_table(identifier)
            .await
            .expect("physical table reloads");
        let tasks: Vec<_> = catalog
            .cached_table(
                identifier,
                loaded.metadata_ref(),
                loaded.metadata_location().map(ToOwned::to_owned),
            )
            .expect("the scoped table builds")
            .scan()
            .build()
            .expect("the scan builds")
            .plan_files()
            .await
            .expect("planning reads the cached manifests")
            .try_collect()
            .await
            .expect("planning streams the cached manifests");
        tasks.len()
    }

    /// Registers `bifrost.datasets.<name>` with one nullable `value` column and
    /// fast-appends one fixture data file, returning the table's binding.
    ///
    /// # Panics
    /// Panics when registration, loading, or the append fails.
    async fn register_with_one_file(
        catalog: &BifrostCatalog,
        tenant: DataTenantId,
        table: &TableRef,
    ) -> crate::catalog::TenantTableBinding {
        catalog
            .register_dataset(
                tenant,
                wyrd_spec::auth::Attribution::unresolved(),
                table.clone(),
                vec![arrow::datatypes::Field::new(
                    "value",
                    arrow::datatypes::DataType::Int64,
                    true,
                )],
                None,
                CompactionRegistration::default(),
            )
            .await
            .expect("dataset registers");

        let binding = crate::catalog::TenantTableBinding::resolve((tenant, table.clone()))
            .expect("binding resolves");
        let physical = catalog
            .iceberg_catalog()
            .load_table(&binding.table_ident())
            .await
            .expect("physical table loads");
        let lower_micros = 1_787_493_600_000_000_i64;
        let partition = crate::catalog::layout::TimeGranularity::Hour
            .bucket(
                chrono::DateTime::from_timestamp_micros(lower_micros)
                    .expect("fixture instant is representable"),
            )
            .expect("fixture instant buckets");
        let location = physical.metadata().location().to_owned();
        let data_file = iceberg::spec::DataFileBuilder::default()
            .content(iceberg::spec::DataContentType::Data)
            .file_path(format!("{location}/data/pinned.parquet"))
            .file_format(iceberg::spec::DataFileFormat::Parquet)
            .partition(iceberg::spec::Struct::from_iter([Some(
                partition.iceberg_partition_literal(),
            )]))
            .record_count(1)
            .file_size_in_bytes(1_024)
            .partition_spec_id(physical.metadata().default_partition_spec_id())
            .sort_order_id(
                i32::try_from(physical.metadata().default_sort_order_id())
                    .expect("fixture sort order id fits i32"),
            )
            .build()
            .expect("fixture data file builds");
        let transaction = Transaction::new(&physical);
        let action = transaction.fast_append().add_data_files([data_file]);
        let applied = ApplyTransactionAction::apply(action, transaction).expect("append applies");
        applied
            .commit(catalog.iceberg_catalog().as_ref())
            .await
            .expect("fast append commits");

        binding
    }

    /// A pinned provider resolves only against the snapshot it names.
    ///
    /// A follower resolves its own catalog handle, so without pinning its leaf
    /// would read whatever snapshot is current when it happens to resolve —
    /// a different file set, and a different schema, from the one the leader
    /// planned, digested, and signed. Naming a snapshot that the table does not
    /// publish must therefore fail to resolve rather than silently fall back to
    /// the current one, which is what this asserts: the committed snapshot
    /// resolves, and a neighbouring id does not.
    ///
    /// It also proves the pin and the scan share one decode: after the pin,
    /// every Avro manifest object is deleted from the warehouse, and a fresh
    /// cached table must still plan the committed file, which it can
    /// only do from the node-wide manifest cache the pin populated.
    ///
    /// # Panics
    /// Panics when the fixture, registration, or commit fails, when the
    /// committed snapshot does not resolve, when an unpublished snapshot id
    /// resolves anyway, or when planning re-reads a manifest the pin decoded.
    #[test]
    fn pinned_provider_refuses_a_snapshot_the_table_does_not_publish() {
        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture");

            let tenant = fixture.data_tenant_id();
            let table = TableRef::new(BifrostNamespace::Datasets, "pinned_provider");
            let binding = register_with_one_file(&catalog, tenant, &table).await;

            let pinned = pin_current(&catalog, tenant, &table).await;
            let snapshot_id = pinned
                .snapshot_id
                .expect("a committed table has a snapshot");
            delete_manifest_objects(warehouse.path());
            assert_eq!(
                planned_file_count(&catalog, &binding.table_ident()).await,
                1,
                "the pin's decoded manifests plan the file"
            );
            catalog
                .pinned_provider(&table, tenant, snapshot_id)
                .await
                .expect("the published snapshot resolves");
            assert!(
                catalog
                    .pinned_provider(&table, tenant, snapshot_id.wrapping_add(1))
                    .await
                    .is_err(),
                "an unpublished snapshot must fail to resolve rather than serve the current one"
            );
        });
    }

    /// A pin taken before a schema and partition-spec revision keeps reading
    /// the snapshot it named: its schema is the one that snapshot was written
    /// under, not the revised current schema, and its file still plans under
    /// the retained spec.
    ///
    /// # Panics
    /// Panics when the fixture, registration, commit, or pin fails, when the
    /// pinned schema shows the revised column, or when the file stops planning.
    #[test]
    fn pinned_snapshot_survives_schema_and_spec_revisions() {
        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture");
            let tenant = fixture.data_tenant_id();
            let table = TableRef::new(BifrostNamespace::Datasets, "pinned_revision");
            let binding = register_with_one_file(&catalog, tenant, &table).await;
            let snapshot_id = pin_current(&catalog, tenant, &table)
                .await
                .snapshot_id
                .expect("a committed table has a snapshot");

            let physical = catalog
                .iceberg_catalog()
                .load_table(&binding.table_ident())
                .await
                .expect("physical table loads");
            let metadata = physical.metadata();
            let current = metadata.current_schema();
            let schema = iceberg::spec::Schema::builder()
                .with_schema_id(current.schema_id() + 1)
                .with_fields(
                    current
                        .as_struct()
                        .fields()
                        .iter()
                        .cloned()
                        .chain([Arc::new(iceberg::spec::NestedField::optional(
                            metadata.last_column_id() + 1,
                            "note",
                            iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::String),
                        ))]),
                )
                .build()
                .expect("revised schema builds");
            let spec = iceberg::spec::UnboundPartitionSpec::builder().build();
            let transaction = Transaction::new(&physical);
            let action = [
                iceberg::TableUpdate::AddSchema { schema },
                iceberg::TableUpdate::SetCurrentSchema { schema_id: -1 },
                iceberg::TableUpdate::AddSpec { spec },
                iceberg::TableUpdate::SetDefaultSpec { spec_id: -1 },
                iceberg::TableUpdate::SetProperties {
                    updates: [(
                        crate::catalog::TABLE_VERSION_PROPERTY.to_owned(),
                        "2".to_owned(),
                    )]
                    .into(),
                },
            ]
            .into_iter()
            .fold(
                transaction.apply_updates(),
                iceberg::transaction::ApplyUpdatesAction::update,
            );
            ApplyTransactionAction::apply(action, transaction)
                .expect("revision applies")
                .commit(catalog.iceberg_catalog().as_ref())
                .await
                .expect("revision commits");
            catalog.evict_current_definition(&table, tenant);

            let current = catalog
                .current_definition(&table, tenant)
                .await
                .expect("the current definition loads");
            assert_eq!(current.table_version.get(), 2);
            let retained = catalog
                .retained_definition(&binding, wyrd_spec::vala::ids::TableVersion::INITIAL)
                .await
                .expect("the retained reference resolves the prior version");
            assert_eq!(
                retained.table_version,
                wyrd_spec::vala::ids::TableVersion::INITIAL
            );
            assert!(
                retained.schema.field_by_name("note").is_none()
                    && current.schema.field_by_name("note").is_some(),
                "each version resolves its own schema"
            );

            let pinned = catalog
                .pinned_provider(&table, tenant, snapshot_id)
                .await
                .expect("the pinned snapshot still resolves after the revision");
            let pinned_schema = datafusion::datasource::TableProvider::schema(&pinned);
            assert!(
                pinned_schema.field_with_name("value").is_ok()
                    && pinned_schema.field_with_name("note").is_err(),
                "the pin reads the schema its snapshot was written under: {pinned_schema:?}"
            );
            assert_eq!(
                planned_file_count(&catalog, &binding.table_ident()).await,
                1,
                "the file written under the retained spec still plans"
            );
        });
    }

    /// Real production pinning resolves the time column from the manifest's
    /// own partition spec and decodes each committed file's bounds.
    ///
    /// The helper-level projection test above supplies an artificial field id
    /// and therefore cannot observe the production defect: production loads a
    /// manifest and must find the field id itself. This test commits four real
    /// data files — valid, missing-upper, wrong-type, and reversed — through an
    /// Iceberg transaction against a real catalog, then pins the sealed table
    /// and reads back exactly what production derived. None of the four has a
    /// `vala.file_list` row, which is the Forge-rewrite shape.
    ///
    /// The malformed case is an unrepresentable instant rather than a
    /// wrong-typed datum: a manifest bound is stored as raw bytes and re-typed
    /// from the writer schema on read, so the wrong-type class is unreachable
    /// through a real manifest and is proven at the projection instead.
    ///
    /// # Panics
    /// Panics when the fixture, registration, commit, or pin fails, or when a
    /// pinned file's derived statistics differ from its manifest evidence.
    #[test]
    fn pinned_snapshot_decodes_manifest_time_bounds_by_partition_source_id() {
        wyrd_runtime::runtime().block_on(async {
            let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
                .await
                .expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = BifrostCatalog::new(
                fixture.catalog_dsn().expose_secret(),
                local_storage_owner(warehouse.path()),
                fixture.vala_postgres().clone(),
            )
            .await
            .expect("redux catalog builds over the fixture");

            let tenant = fixture.data_tenant_id();
            let table = TableRef::new(BifrostNamespace::Datasets, "pinned_bounds");
            catalog
                .register_dataset(
                    tenant,
                    wyrd_spec::auth::Attribution::unresolved(),
                    table.clone(),
                    vec![arrow::datatypes::Field::new(
                        "value",
                        arrow::datatypes::DataType::Int64,
                        true,
                    )],
                    None,
                    CompactionRegistration::default(),
                )
                .await
                .expect("dataset registers");

            let binding = crate::catalog::TenantTableBinding::resolve((tenant, table.clone()))
                .expect("binding resolves");
            let physical = catalog
                .iceberg_catalog()
                .load_table(&binding.table_ident())
                .await
                .expect("physical table loads");
            let field_id = crate::catalog::TimeAxis::iceberg_field_id(
                physical.metadata().default_partition_spec(),
            )
            .expect("the physical table partitions on its time column");

            let lower_micros = 1_787_493_600_000_000_i64;
            let upper_micros = 1_787_497_200_000_000_i64;
            let cases = manifest_cases(lower_micros, upper_micros);
            let data_files = manifest_data_files(&physical, field_id, &cases, lower_micros);

            let transaction = Transaction::new(&physical);
            let action = transaction.fast_append().add_data_files(data_files);
            let applied =
                ApplyTransactionAction::apply(action, transaction).expect("append applies");
            applied
                .commit(catalog.iceberg_catalog().as_ref())
                .await
                .expect("fast append commits");

            let pinned = pin_current(&catalog, tenant, &table).await;
            assert_eq!(
                pinned.iceberg_files.len(),
                cases.len(),
                "every committed file must reach the pinned cut"
            );
            for case in &cases {
                let file = pinned
                    .iceberg_files
                    .iter()
                    .find(|file| file.file_path.ends_with(case.name))
                    .unwrap_or_else(|| panic!("{} is pinned", case.name));
                assert_eq!(file.row_count, 4_096, "{} row count", case.name);
                assert_eq!(file.file_size, 2_097_152, "{} file size", case.name);
                assert_eq!(
                    file.event_time, case.expected,
                    "{} event-time statistics",
                    case.name
                );
            }
        });
    }
}
