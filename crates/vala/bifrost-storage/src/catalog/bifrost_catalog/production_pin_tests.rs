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
/// Creation under deployment default A stores A; only a table created
/// under a later default B stores B, and re-registering the first under B
/// leaves its stored target unchanged.
///
/// # Panics
/// Panics when the fixture, a registration, or a load fails, or when a
/// stored target differs from the default its table was created under.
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
async fn planned_file_count(catalog: &BifrostCatalog, identifier: &iceberg::TableIdent) -> usize {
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
pub(super) async fn register_with_one_file(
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
    append_one_file(catalog, &binding, "pinned.parquet").await;
    binding
}

/// Fast-appends one fixture data file called `name` to `binding`'s table, an
/// ordinary publication that changes no definition.
///
/// # Panics
/// Panics when loading or the append fails.
pub(super) async fn append_one_file(
    catalog: &BifrostCatalog,
    binding: &crate::catalog::TenantTableBinding,
    name: &str,
) {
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
        .file_path(format!("{location}/data/{name}"))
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

/// Commits a revision of `binding`'s table that adds an optional `note`
/// column and an unpartitioned default spec, stamped as table version 2.
///
/// # Panics
/// Panics when the table fails to load or the revision fails to build,
/// apply, or commit.
async fn commit_schema_and_spec_revision(
    catalog: &BifrostCatalog,
    binding: &crate::catalog::TenantTableBinding,
) {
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

        commit_schema_and_spec_revision(&catalog, &binding).await;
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
        let applied = ApplyTransactionAction::apply(action, transaction).expect("append applies");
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
