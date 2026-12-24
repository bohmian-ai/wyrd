//! Redux-owned tenant-qualified Bifrost catalog.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use arrow::datatypes::{Field, Schema, SchemaRef};
use iceberg::io::object_cache::ObjectCache;
use iceberg::io::{FileIO, FileIOBuilder};
use iceberg::spec::{self, FormatVersion, TableMetadata, TableMetadataRef};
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

use crate::catalog::cut_cache::{CUT_CHANNEL, CutCache, ListenedCache, LiveFiles};
use crate::catalog::error::BifrostCatalogError;
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_sql;
use crate::catalog::layout::PhysicalLayout;
use iceberg::io::StorageFactory;

use crate::catalog::compaction::{
    CompactionRegistration, explicit_compaction_target, explicit_compaction_type,
};
use crate::catalog::iceberg_storage::{BifrostIcebergStorage, BifrostIcebergStorageFactory};
use crate::catalog::storage::{iceberg_catalog_properties, warehouse_uri};
use crate::catalog::wire::{
    described_fields_from_stored_schema, entry_from_listing, entry_from_row, layout_wire_from_row,
    reject_reserved_field_names,
};
use crate::catalog::{TableAlteration, TableRef, TenantTableBinding};
use crate::namespaces::BifrostNamespace;
use crate::schema::SchemaFingerprint;
use crate::storage::BifrostStorage;
use crate::tables::{BuiltinTableDefinition, builtin_table};
use iceberg_datafusion::IcebergStaticTableProvider;

mod priming;
mod snapshot;

use priming::{DocumentCharge, MetadataCache};
pub use priming::{PrimingBudget, PrimingLease};
pub use snapshot::{CachedPinnedSnapshot, CachedSnapshotDataFile};
use snapshot::{SNAPSHOT_CACHE_MAX_BYTES, SnapshotCache, SnapshotCacheKey};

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

/// Digests the ordered, post-subtraction hot manifest of one cut.
///
/// An empty manifest uses the precomputed [`EMPTY_HOT_MANIFEST_DIGEST`].
fn hot_manifest_digest(hot_files: &[HotFileRow]) -> String {
    if hot_files.is_empty() {
        return EMPTY_HOT_MANIFEST_DIGEST.to_owned();
    }
    digest_strings(hot_files.iter().map(|row| {
        format!(
            "{}:{}:{}:{}",
            row.file_path, row.file_size, row.wal_lsn_min, row.wal_lsn_max
        )
    }))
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
    pub cached_snapshot: Arc<CachedPinnedSnapshot>,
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
    metadata_cache: MetadataCache,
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
    /// Whether [`Self::watch_cuts`] is subscribed, for a caller that must wait
    /// for it; see [`Self::cut_listener_ready`].
    listener_live: Arc<tokio::sync::watch::Sender<bool>>,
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
    pub fn of_metadata(fqn: &str, metadata: &TableMetadata) -> Result<Self, BifrostCatalogError> {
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

/// Cut metadata documents read from object storage, past the node's
/// metadata cache, in serialized tests.
#[cfg(any(test, feature = "test-support"))]
static TEST_METADATA_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Resets and returns the cut metadata documents read from object storage.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_metadata_reads_for_test() -> usize {
    TEST_METADATA_READS.swap(0, std::sync::atomic::Ordering::SeqCst)
}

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

    /// Like [`Self::read_cut_cached`], reusing already-resolved
    /// [`TenantTableBinding`]s and returning shared `Arc<TableCut>` handles so
    /// cache hits avoid deep-cloning `TableCut`.
    ///
    /// # Errors
    /// Returns the errors of [`Self::read_cut`]; a cache hit cannot fail.
    pub async fn read_cut_cached_for_bindings(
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
                    self.listener_live.send_replace(live);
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
    pub async fn materialize_cut_for_binding(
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
        let document = self.cut_metadata(&acquired).await?;
        let (iceberg_table, pinned) = self
            .pinned_snapshot(&binding, &acquired, document, None)
            .await?;
        self.reconcile_cut(binding, &acquired, iceberg_table, pinned, None)
    }

    /// Reconciles `acquired`'s hot candidates against its `pinned` snapshot and
    /// records the live files, under `lease` when priming holds one.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::AmbiguousPublication`] when a candidate
    /// cannot be placed, and [`BifrostCatalogError::MetadataMismatch`] when a
    /// hot row violates the binding.
    fn reconcile_cut(
        &self,
        binding: TenantTableBinding,
        acquired: &TableCut,
        iceberg_table: Table,
        pinned: Arc<CachedPinnedSnapshot>,
        lease: Option<&PrimingLease>,
    ) -> Result<PinnedSealedTable, BifrostCatalogError> {
        let tenant = binding.tenant;
        let table_uid = TableUid::from_bytes(acquired.identity.table_uid);
        let publication_revisions = acquired.publication_revisions.clone();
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
            let table = CutTableRef {
                namespace_name: &binding.logical_namespace,
                table_name: &binding.table_name,
            };
            let hot = hot_files.iter().map(|row| row.file_path.as_str());
            let bytes = lease.map_or(0, |_| {
                LiveFiles::estimate_bytes(&table, &pinned.file_paths, hot.clone())
            });
            PrimingLease::publish_through(lease, bytes, || {
                let resources = self.snapshot_cache.resources.as_ref();
                let paths = &pinned.file_paths;
                self.cut_cache
                    .retire_dropped_files(tenant, &table, paths, hot, files, resources)
                    .then_some(())
            });
        }
        let estimated_bytes = hot_cut_bytes(&binding, &hot_files, pinned.estimated_bytes)?;
        metrics::counter!(
            "bifrost_oracle_files_pruned_total",
            "source" => "hot_sealed",
            "reason" => "snapshot_overlap"
        )
        .increment(cut.represented as u64);
        let hot_manifest_digest = hot_manifest_digest(&hot_files);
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

    /// Returns the immutable metadata document at `acquired`'s location, read
    /// once per node and then served from the metadata cache.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Iceberg`] when the document cannot be
    /// read or parsed, including a test-injected missing document.
    async fn cut_metadata(
        &self,
        acquired: &TableCut,
    ) -> Result<(TableMetadataRef, DocumentCharge), BifrostCatalogError> {
        let location = &acquired.metadata_location;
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
            let missing = format!("{location}.removed");
            TableMetadata::read_from(&self.file_io, &missing).await?;
        }
        if let Some(document) = self.metadata_cache.get(location) {
            return Ok(document);
        }
        let document = (self.read_metadata(location).await?, None);
        self.metadata_cache
            .insert(location.clone(), document.clone());
        Ok(document)
    }

    /// Reads and parses the metadata document at `location`, caching nothing.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Iceberg`] when it cannot be read or
    /// parsed.
    async fn read_metadata(&self, location: &str) -> Result<TableMetadataRef, BifrostCatalogError> {
        #[cfg(any(test, feature = "test-support"))]
        TEST_METADATA_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Arc::new(
            TableMetadata::read_from(&self.file_io, location).await?,
        ))
    }

    /// Returns the read table and validated snapshot for one cut, served from
    /// the snapshot cache when this node already pinned the same
    /// `(tenant, table_uid, metadata_location, snapshot_id)`.
    ///
    /// A miss pins the snapshot and offers it to the ledger-admitted cache,
    /// which may return it uncached.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Iceberg`] when the read table cannot be
    /// built, and the [`CachedPinnedSnapshot::pin`] errors on a miss.
    async fn pinned_snapshot(
        &self,
        binding: &TenantTableBinding,
        acquired: &TableCut,
        (metadata, document): (TableMetadataRef, DocumentCharge),
        lease: Option<&PrimingLease>,
    ) -> Result<(Table, Arc<CachedPinnedSnapshot>), BifrostCatalogError> {
        let metadata_location = &acquired.metadata_location;
        let snapshot_key: SnapshotCacheKey = (
            binding.tenant,
            TableUid::from_bytes(acquired.identity.table_uid),
            metadata_location.clone(),
            metadata.current_snapshot_id(),
        );
        if let Some(cached) = self.snapshot_cache.get(&snapshot_key) {
            let table = if let Some(table) = cached.iceberg_table.clone() {
                table
            } else {
                let identifier = binding.table_ident();
                self.cached_table(&identifier, metadata, Some(metadata_location.clone()))?
            };
            return Ok((table, cached));
        }
        let identifier = binding.table_ident();
        let iceberg_table =
            self.cached_table(&identifier, metadata, Some(metadata_location.clone()))?;
        let manifests = match lease {
            Some(_) => self.uncached_manifests(&iceberg_table)?,
            None => iceberg_table.object_cache(),
        };
        let built =
            CachedPinnedSnapshot::pin(&iceberg_table, &manifests, binding, document).await?;
        let pinned = self.snapshot_cache.insert(snapshot_key, built, lease);
        Ok((iceberg_table, pinned))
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

    /// Converts one already validated relative table object path into a storage URI.
    ///
    /// # Errors
    ///
    /// Returns a binding error when the path escapes the tenant-qualified table prefix.
    pub fn object_location(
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
            metadata_cache: MetadataCache::new(METADATA_CACHE_ENTRIES),
            snapshot_cache,
            current: Arc::default(),
            cut_cache: Arc::default(),
            listener_live: Arc::default(),
            default_target_file_size_bytes:
                crate::catalog::compaction::DEFAULT_TARGET_FILE_SIZE_BYTES,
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
    /// its cuts and live file sets. That ends every priming lease, so no
    /// charged metadata document can be added once the resident ones drop.
    pub fn retire_oracle_caches(&self) {
        self.snapshot_cache.retire();
        self.cut_cache.retire();
        self.drop_metadata_documents();
    }

    /// Borrows the node's one storage owner this catalog binds Iceberg to.
    #[must_use]
    pub fn storage(&self) -> &Arc<BifrostStorage> {
        self.objects.storage()
    }

    /// Borrows this warehouse's object store, the one `DataFusion`'s Parquet scan
    /// and Iceberg's footer loads read every Oracle object through.
    #[must_use]
    pub fn objects(&self) -> &Arc<BifrostIcebergStorage> {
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
    pub fn postgres(&self) -> &ValaPostgres {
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
    pub async fn publish_pinned_snapshot(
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
    pub const fn default_target_file_size_bytes(&self) -> u64 {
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
            let AlterationPlan {
                updates,
                next,
                fingerprint,
                layout_json,
            } = AlterationPlan::new(
                &fqn,
                physical.metadata(),
                &current,
                builtin,
                &alteration,
                &row.fingerprint,
            )?;
            let table_uid = TableUid::from_row(&row.table_uid, &fqn)?;
            let base_location = physical.metadata_location_result()?;
            let (metadata, location) = write_altered_metadata(&physical, updates).await?;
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

        record_altered_definition(
            &mut conn,
            table_uid,
            &fqn,
            &fingerprint,
            &layout_json,
            &binding,
        )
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
        let metadata = if let Some((metadata, _)) = self.metadata_cache.get(&location) {
            metadata
        } else {
            let metadata = Arc::new(TableMetadata::read_from(&self.file_io, &location).await?);
            self.metadata_cache
                .insert(location.clone(), (Arc::clone(&metadata), None));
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

    /// Return the physical Arrow schema a follower scan assignment must be
    /// built against for one tenant-qualified table.
    ///
    /// This is the provider's schema including managed columns, not the
    /// registered user schema. Both the assignment's projection closure and its
    /// fingerprint are derived from it, and the follower re-derives the same
    /// schema after resolution, so a caller that guesses either one is rejected.
    ///
    /// It is the Arrow form of the current definition's Iceberg schema, the
    /// same conversion the scan provider applies, so it answers from this
    /// node's cached registration and definition and issues no statement
    /// while both are warm. A caller holding a newer fingerprint evicts the
    /// definition with [`Self::evict_current_definition`] and asks again.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant does not
    /// own the registration, and a catalog error when the current definition
    /// cannot be loaded or its schema has no Arrow form.
    pub async fn assignment_schema(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<SchemaRef, BifrostCatalogError> {
        self.registration(table, tenant).await?;
        let definition = self.current_definition(table, tenant).await?;
        let schema: SchemaRef =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&definition.schema)?);
        Ok(crate::schema::promote_utf8_to_view(&schema))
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

    /// List one bounded page of registrations under the exact tenant RLS
    /// bind, in byte order of their FQN: those starting with `prefix` and
    /// sorting after `after`, at most `limit`, in one statement.
    ///
    /// A registration whose namespace is no longer a [`BifrostNamespace`] is
    /// left out, as [`Self::list_tables`] leaves it out, so a page may hold
    /// fewer than `limit` entries.
    ///
    /// # Errors
    /// Returns a catalog error when SQL or row projection fails.
    pub async fn list_table_page(
        &self,
        tenant: DataTenantId,
        prefix: &str,
        after: &str,
        limit: u32,
    ) -> Result<Vec<BifrostTableEntry>, BifrostCatalogError> {
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let rows = vala_sql::queries::olap_catalog::list_table_page(
            &mut conn,
            prefix,
            after,
            i64::from(limit),
        )
        .await?;
        conn.commit().await?;
        rows.iter()
            .filter(|row| BifrostNamespace::split_fqn(&row.fqn).is_some())
            .map(entry_from_listing)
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

/// One planned table edit, ready to write beside the current metadata.
struct AlterationPlan {
    /// Iceberg updates that produce the edited definition, ending with the
    /// next table-version stamp.
    updates: Vec<iceberg::TableUpdate>,
    /// Table version the edit publishes.
    next: TableVersion,
    /// User-schema fingerprint the control row records for the edit.
    fingerprint: [u8; 32],
    /// Canonical physical-layout projection the control row records.
    layout_json: serde_json::Value,
}

impl AlterationPlan {
    /// Plans `alteration` against the `current` definition of `physical`.
    ///
    /// The edited schema and layout pass through the one registration layout
    /// validator. A built-in keeps its canonical fingerprint, as does an edit
    /// that leaves the schema unchanged; `stored_fingerprint` is the control
    /// row's.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Registration`] carrying
    /// `InvalidTableEdit` for an edit with no effective change or outside the
    /// contract, `TableVersionExhausted` at the maximum version, a layout or
    /// schema refusal from validation, and metadata or Iceberg errors otherwise.
    fn new(
        fqn: &str,
        physical: &TableMetadata,
        current: &TableDefinition,
        builtin: Option<&BuiltinTableDefinition>,
        alteration: &TableAlteration,
        stored_fingerprint: &[u8],
    ) -> Result<Self, BifrostCatalogError> {
        use wyrd_spec::vala::BifrostError;

        let edited = crate::catalog::alteration::edited_definition(
            fqn,
            current,
            physical,
            builtin.is_some(),
            alteration,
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
            resolve_registration_layout(fqn, &[], Some(&edited.layout), Some(arrow_schema))?;
        let mut updates = crate::catalog::alteration::definition_updates(
            fqn,
            physical,
            current,
            edited.schema,
            &layout,
        )
        .map_err(BifrostCatalogError::Registration)?;
        if updates.is_empty() {
            return Err(BifrostCatalogError::Registration(
                BifrostError::InvalidTableEdit {
                    table: fqn.to_owned(),
                    violation: wyrd_spec::vala::TableEditViolation::NoEffectiveChange,
                    column: None,
                },
            ));
        }
        let next = current.table_version.next().ok_or_else(|| {
            BifrostCatalogError::Registration(BifrostError::TableVersionExhausted {
                table: fqn.to_owned(),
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
            _ => stored_fingerprint.try_into().map_err(|_| {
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
        Ok(Self {
            updates,
            next,
            fingerprint,
            layout_json,
        })
    }
}

/// Refreshes an edited table's control row and announces the definition
/// change inside the caller's tenant transaction, so both commit with the
/// published pointer or not at all.
///
/// The conflict update keeps the row's stored creator attribution.
///
/// # Errors
/// Returns [`BifrostCatalogError`] carrying the SQL error of either statement.
async fn record_altered_definition(
    conn: &mut wyrd_sql::TenantConn<'_>,
    table_uid: TableUid,
    fqn: &str,
    fingerprint: &[u8; 32],
    layout_json: &serde_json::Value,
    binding: &TenantTableBinding,
) -> Result<(), BifrostCatalogError> {
    vala_sql::queries::olap_catalog::upsert_table(
        conn,
        table_uid.as_bytes(),
        fqn,
        fingerprint,
        layout_json,
        Attribution::unresolved(),
    )
    .await?;
    vala_sql::queries::oracle_reader_authority::BifrostTableMaintenanceAuthority::new(conn)
        .announce_definition_change(CutTableRef {
            namespace_name: &binding.logical_namespace,
            table_name: &binding.table_name,
        })
        .await?;
    Ok(())
}

/// Writes the metadata that `updates` produce from `physical`'s current
/// metadata as the next metadata file beside it, returning the metadata and
/// its location.
///
/// The written file becomes the table's definition only when the caller's
/// tenant transaction publishes it; otherwise it stays unreferenced.
///
/// # Errors
/// Returns [`BifrostCatalogError::Iceberg`] when the table has no metadata
/// location, an update does not apply, or the file cannot be written.
async fn write_altered_metadata(
    physical: &Table,
    updates: Vec<iceberg::TableUpdate>,
) -> Result<(TableMetadata, String), BifrostCatalogError> {
    use std::str::FromStr;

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
    Ok((metadata, location.to_string()))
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
        user_fields: described.user,
        correlation_fields: described.correlation,
        envelope_fields: described.envelope,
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
mod physical_schema_tests;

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
mod tests;

#[cfg(all(test, feature = "test-support"))]
mod production_pin_tests;
