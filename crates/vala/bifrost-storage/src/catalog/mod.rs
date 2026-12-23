//! Redux-owned tenant-qualified catalog and physical table identity.

/// Exact wire name of the single Iceberg catalog every Bifrost table lives in.
///
/// Forge task identities, reader protection headers, and the loaded
/// `SqlCatalog` all persist this string, and a mismatch between any two of them
/// is a table-identity error rather than a naming preference. Keeping one
/// source constant is what lets a durable row assert catalog equality instead
/// of trusting a literal repeated at each call site.
pub const BIFROST_CATALOG_NAME: &str = "wyrd-redux";

mod alteration;
mod bifrost_catalog;
pub mod compaction;
mod cut_cache;
mod error;
pub mod event_time;
mod iceberg_sql;
pub mod iceberg_storage;
pub mod layout;
mod logical_table_identity;
pub mod physical_partition;
mod storage;
pub mod table_ref;
pub mod tenant_table;
mod wire;

pub use alteration::TableAlteration;
pub use bifrost_catalog::{
    BifrostCatalog, CreateTableRequest, MAX_PHYSICAL_LEAF_COLUMNS, PinnedIcebergFile,
    PinnedSealedTable, PrimingBudget, PrimingLease, TableDefinition, TableUid,
};
pub use bifrost_catalog::{CachedPinnedSnapshot, CachedSnapshotDataFile};
#[cfg(any(test, feature = "test-support"))]
pub use bifrost_catalog::{
    inject_metadata_not_found_for_test, pause_next_alter_after_publication_for_test,
    reset_cut_reads_for_test, reset_metadata_reads_for_test, reset_sealed_pin_count_for_test,
    sealed_pin_count_for_test,
};
pub use compaction::CompactionRegistration;
pub use error::BifrostCatalogError;
#[cfg(any(test, feature = "test-support"))]
pub use iceberg_storage::BifrostIcebergStorage;
pub use layout::{
    LayoutSortKey, NullOrder, PhysicalLayout, SortDirection, TABLE_VERSION_PROPERTY, TimeAxis,
    TimeColumnValues, TimeGranularity, TimePartition, TimePartitionError, TimePrecision,
};
pub use logical_table_identity::{LogicalTableIdentity, PhysicalTableProjection};
pub use physical_partition::{PartitionScheme, PhysicalPartition, PhysicalPartitionError};
pub use storage::warehouse_uri;
pub use table_ref::TableRef;
pub use tenant_table::PhysicalBindingFacts;
pub use tenant_table::{TenantTableBinding, TenantTableBindingError, TenantTableKey};
