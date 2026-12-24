use std::collections::HashMap;

use arrow::datatypes::{DataType, Field};

use super::{
    CompactionRegistration, MAX_PHYSICAL_LEAF_COLUMNS, PinnedIcebergFile,
    resolve_registration_layout,
};
use crate::catalog::compaction::{
    COMPACTION_TYPE_PROPERTY, ForgeCompactionType, TARGET_FILE_SIZE_PROPERTY,
};
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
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
    let cache = super::SnapshotCache::new(super::SNAPSHOT_CACHE_MAX_BYTES, Some(oracle.metadata()));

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
        _document: None,
    };

    let held = cache.insert(key.clone(), make_snapshot(), None);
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
    let uncached = cache.insert(key.clone(), make_snapshot(), None);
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
    let cache = super::SnapshotCache::new(super::SNAPSHOT_CACHE_MAX_BYTES, Some(oracle.metadata()));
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
        None,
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
        None,
    );
    assert_eq!(late.snapshot_id, Some(1), "late insert still serves");
    assert_eq!(late.charged_bytes(), 0, "late insert holds no reservation");
    assert!(cache.get(&late_key).is_none(), "late insert is not cached");
    assert_eq!(used(), idle, "late insert charges nothing");
}

/// A snapshot whose lease ended or whose bytes exceed the priming budget is
/// returned uncached and leaves no charge once dropped, while an admitted one
/// is a hit for the next reader and costs the budget what it charges.
///
/// # Panics
/// Panics when a ledger snapshot fails or an admission assertion fails.
#[test]
fn a_leased_snapshot_is_cached_only_while_admitted() {
    use std::sync::Arc;

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let cache = super::SnapshotCache::new(super::SNAPSHOT_CACHE_MAX_BYTES, Some(oracle.metadata()));
    let tenant = wyrd_spec::DataTenantId::new_v7();
    let key = (
        tenant,
        crate::catalog::TableUid::new_v7(),
        "s3://bucket/v1.metadata.json".to_owned(),
        Some(1),
    );
    let lease = |budget: &Arc<super::PrimingBudget>| {
        super::PrimingLease::for_test(
            tenant,
            crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Datasets, "primed"),
            Arc::clone(budget),
        )
    };
    let insert = |lease: &super::PrimingLease| {
        cache.insert(
            key.clone(),
            super::CachedPinnedSnapshot::empty_for_test(),
            Some(lease),
        )
    };

    let tight = Arc::new(super::PrimingBudget::new(1, None));
    assert_eq!(
        insert(&lease(&tight)).charged_bytes(),
        0,
        "a refused snapshot reports itself uncached"
    );
    assert!(tight.is_exhausted());
    assert!(
        cache.get(&key).is_none(),
        "an over-budget snapshot is dropped"
    );
    assert_eq!(used(), idle, "a refused snapshot leaves no charge");

    let roomy = Arc::new(super::PrimingBudget::new(1 << 20, None));
    let ended = lease(&roomy);
    ended.invalidate_for_test();
    drop(insert(&ended));
    assert!(cache.get(&key).is_none(), "a stale snapshot is dropped");
    assert_eq!((used(), roomy.spent()), (idle, 0));

    let admitted = insert(&lease(&roomy));
    assert!(cache.get(&key).is_some());
    assert_eq!(roomy.spent(), admitted.charged_bytes());
    assert_eq!(used(), idle + roomy.spent());
}

/// A metadata document is charged while anything keeps it in memory: a
/// snapshot pinned from it holds the charge after the document's own entry is
/// gone. A document the budget or an ended lease refuses is neither cached nor
/// charged.
///
/// # Panics
/// Panics when the fixture metadata does not parse, a ledger snapshot fails,
/// or an admission assertion fails.
#[test]
fn a_snapshot_keeps_its_metadata_document_charged() {
    use mini_moka::sync::ConcurrentCacheExt as _;
    use std::sync::Arc;

    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let metadata: iceberg::spec::TableMetadataRef = Arc::new(
        serde_json::from_value(serde_json::json!({
            "format-version": 2,
            "table-uuid": "9c12d441-03fe-4693-9a96-a0705ddf69c1",
            "location": "s3://bucket/t",
            "last-sequence-number": 0,
            "last-updated-ms": 1,
            "last-column-id": 1,
            "current-schema-id": 0,
            "schemas": [{"type": "struct", "schema-id": 0, "fields": [
                {"id": 1, "name": "id", "required": true, "type": "long"}]}],
            "default-spec-id": 0,
            "partition-specs": [{"spec-id": 0, "fields": []}],
            "last-partition-id": 999,
            "default-sort-order-id": 0,
            "sort-orders": [{"order-id": 0, "fields": []}]
        }))
        .expect("metadata parses"),
    );
    let documents = super::MetadataCache::new(8);
    let publish = |budget: &Arc<super::PrimingBudget>, ended: bool| {
        let table =
            crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Datasets, "primed");
        let lease = super::PrimingLease::for_test(
            wyrd_spec::DataTenantId::new_v7(),
            table,
            Arc::clone(budget),
        );
        if ended {
            lease.invalidate_for_test();
        }
        lease.publish_metadata(&documents, "v1", &metadata)
    };
    let budget = |limit| Arc::new(super::PrimingBudget::new(limit, Some(oracle.metadata())));

    let (tight, roomy) = (budget(1), budget(1 << 20));
    assert!(publish(&tight, false).is_none() && publish(&roomy, true).is_none());
    assert!(documents.get(&"v1".to_owned()).is_none());
    assert_eq!((used(), tight.spent(), roomy.spent()), (idle, 0, 0));

    let charge = publish(&roomy, false);
    assert!(charge.is_some() && roomy.spent() > 0);
    assert_eq!(used(), idle + roomy.spent());
    let snapshot = super::CachedPinnedSnapshot {
        _document: charge,
        ..super::CachedPinnedSnapshot::empty_for_test()
    };
    documents.invalidate(&"v1".to_owned());
    documents.sync();
    assert_eq!(
        used(),
        idle + roomy.spent(),
        "the snapshot keeps the document"
    );
    drop(snapshot);
    assert_eq!(used(), idle);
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
        assert_eq!(
            properties
                .get(COMPACTION_TYPE_PROPERTY)
                .map(String::as_str)
                .map(ForgeCompactionType::parse),
            Some(Ok(kind))
        );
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
        HashMap::from([(TARGET_FILE_SIZE_PROPERTY.to_owned(), "1".to_owned())]),
        "an omitted target stores the supplied default and an omitted type nothing"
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
